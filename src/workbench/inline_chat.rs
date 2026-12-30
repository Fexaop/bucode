//! Inline editor chat: VS Code's `editorChat.start` overlay state, editor
//! context requests, streaming parts, keyboard handling and card rendering.
//!
//! Kept completely separate from the chat panel state (`chat_messages`,
//! `chat_input`, sessions) so inline requests never leak into or cancel the
//! panel session. There is no full-document snapshot until submit time.

use std::path::PathBuf;

use blenderui::prelude::*;

use crate::model::document::Position;
use crate::services::exthost::{
    ExtChatEditorContext, ExtChatFollowup, ExtChatPart, ExtPosition, ExtRange, ExtSelection,
};

use super::chat::{
    ChatEditStatus, ChatFollowup, ChatPart, ChatParticipantEntry, MAX_CHAT_ERROR_BYTES,
    MAX_CHAT_FIELD_BYTES, MAX_CHAT_FOLLOWUPS, MAX_CHAT_INPUT_BYTES, MAX_CHAT_PARTS,
    bound_chat_bytes, is_chat_edit_kind, push_bounded_chat_input, render_chat_part,
    transition_pending_chat_edits, validated_chat_part,
};
use super::icons;
use super::{
    FocusArea, OpenDoc, Workbench, delete_word_backward, delete_word_forward,
};

/// Maximum attachment chips carried by one inline chat session.
pub(super) const MAX_INLINE_ATTACHMENTS: usize = 16;
/// Recent inline request ids kept so late extension events after done/close
/// are swallowed instead of falling through into panel chat.
const MAX_INLINE_KNOWN_REQUESTS: usize = 32;
/// Card width bounds in logical pixels.
const INLINE_CARD_MIN_W: f32 = 300.0;
const INLINE_CARD_MAX_W: f32 = 460.0;

/// Workbench-owned inline chat session state. Public fields allow integration
/// tests to inspect the exact request lifecycle without touching the panel.
#[derive(Clone, Debug, Default)]
pub struct InlineChatState {
    pub open: bool,
    /// Target document key (real path, or an `untitled:` sentinel).
    pub doc_path: Option<PathBuf>,
    /// Active editor split group when the session started.
    pub group: usize,
    /// Clamped anchor position for overlay placement.
    pub position: Option<Position>,
    /// Resolved inline participant id.
    pub participant: Option<String>,
    pub input: String,
    pub attachments: Vec<String>,
    pub parts: Vec<ChatPart>,
    pub followups: Vec<ChatFollowup>,
    pub pending: bool,
    /// Request id of the in-flight/last submitted request while open.
    pub request_id: Option<i64>,
    pub error: Option<String>,
    pub cancelled: bool,
    /// Last submitted slash command, when contributed by the participant.
    pub command: Option<String>,
}

/// Stable document identity for matching an inline session to its editor.
/// Untitled buffers have no path, so use a name-based sentinel.
pub(super) fn inline_chat_doc_key(open: &OpenDoc) -> PathBuf {
    match &open.doc.path {
        Some(path) => path.clone(),
        None => PathBuf::from(format!(
            "untitled:{}",
            open.untitled
                .as_deref()
                .filter(|name| !name.is_empty())
                .unwrap_or("Untitled")
        )),
    }
}

/// Prefer Copilot's editor inline participant, then fall back to the first
/// editor-location participant contributed by any enabled extension.
pub(super) fn preferred_inline_participant_id(
    participants: &[ChatParticipantEntry],
) -> Option<String> {
    if participants.is_empty() {
        return None;
    }
    if let Some(exact) = participants
        .iter()
        .find(|p| p.id == "github.copilot.editingSessionEditor")
    {
        return Some(exact.id.clone());
    }
    if let Some(insensitive) = participants.iter().find(|p| {
        p.id.to_ascii_lowercase()
            .contains("editingsessioneditor")
    }) {
        return Some(insensitive.id.clone());
    }
    if let Some(session) = participants
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case("github.copilot.editingSession"))
    {
        return Some(session.id.clone());
    }
    participants.first().map(|p| p.id.clone())
}

/// Parse a submitted inline prompt the same way as the panel: a leading
/// `/command` only becomes a participant command when it is declared.
pub(super) fn parse_inline_prompt(raw: &str, commands: &[String]) -> (Option<String>, String) {
    if let Some(rest) = raw.strip_prefix('/') {
        let mut split = rest.splitn(2, char::is_whitespace);
        let name = split.next().unwrap_or("").trim();
        if !name.is_empty() && commands.iter().any(|command| command == name) {
            return (
                Some(name.to_string()),
                split.next().unwrap_or("").trim_start().to_string(),
            );
        }
    }
    (None, raw.to_string())
}

fn bound_inline_attachments(attachments: Vec<String>) -> Vec<String> {
    attachments
        .into_iter()
        .filter(|item| !item.trim().is_empty())
        .take(MAX_INLINE_ATTACHMENTS)
        .map(|item| bound_chat_bytes(&item, MAX_CHAT_FIELD_BYTES))
        .collect()
}

fn inline_attachment_label(attachment: &str) -> String {
    let trimmed = attachment.trim();
    let basename = trimmed
        .rsplit(|ch| ch == '/' || ch == '\\')
        .next()
        .unwrap_or(trimmed);
    let label = if basename.is_empty() { trimmed } else { basename };
    bound_chat_bytes(label, 256)
}

impl Workbench {
    /// Resolve the inline session key for an open document index.
    pub(super) fn inline_doc_key(&self, idx: usize) -> Option<PathBuf> {
        self.docs.get(idx).map(inline_chat_doc_key)
    }

    /// Open inline chat for the active editor, as triggered by
    /// `vscode.editorChat.start` / `inlineChat.start` / `interactiveEditor.start`.
    pub fn inline_chat_start(
        &mut self,
        message: Option<String>,
        auto_send: bool,
        initial_range: Option<ExtRange>,
        initial_selection: Option<ExtSelection>,
        position: Option<ExtPosition>,
        attachments: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        // Replacing an in-flight inline session cancels its old request first.
        if self.inline_chat.pending {
            if let Some(id) = self.inline_chat.request_id {
                if let Some(host) = &self.exthost {
                    host.cancel_chat(id);
                }
            }
        }
        let Some(idx) = self.active.filter(|&idx| idx < self.docs.len()) else {
            self.close_inline_chat_state();
            cx.notify();
            return;
        };
        let doc_path = self.inline_doc_key(idx);
        let group = self
            .split
            .as_ref()
            .map(|split| split.active_group)
            .unwrap_or(0);

        let target = {
            let open = &mut self.docs[idx];
            let doc = &mut open.doc;
            if let Some(selection) = initial_selection {
                let anchor = Self::doc_position_from_ext(doc, selection.anchor);
                let active = Self::doc_position_from_ext(doc, selection.active);
                doc.set_selection(anchor, active);
            } else if let Some(range) = initial_range {
                let anchor = Self::doc_position_from_ext(doc, range.start);
                let active = Self::doc_position_from_ext(doc, range.end);
                doc.set_selection(anchor, active);
            } else if let Some(pos) = position {
                let cursor = Self::doc_position_from_ext(doc, pos);
                doc.set_cursor(cursor, false);
            }
            let target = match position {
                Some(pos) => doc.clamp_pos(Self::doc_position_from_ext(doc, pos)),
                None => {
                    let selection = doc.selection;
                    let start = if selection.anchor <= selection.cursor {
                        selection.anchor
                    } else {
                        selection.cursor
                    };
                    doc.clamp_pos(start)
                }
            };
            open.clear_multi_cursors();
            target
        };
        self.ensure_cursor_visible();
        self.clamp_scroll();

        let participants = self.chat_inline_participants();
        let participant = preferred_inline_participant_id(&participants);
        let input = bound_chat_bytes(&message.unwrap_or_default(), MAX_CHAT_INPUT_BYTES);
        let attachments = bound_inline_attachments(attachments);

        // Dismiss transient editor widgets that could overlap or steal keys.
        self.completion = None;
        self.hover = None;
        self.signature_help = None;
        self.signature_help_pending = false;
        self.context_menu = None;
        self.dragging = false;
        self.focus = FocusArea::InlineChat;

        self.inline_chat = InlineChatState {
            open: true,
            doc_path,
            group,
            position: Some(target),
            participant,
            input,
            attachments,
            parts: Vec::new(),
            followups: Vec::new(),
            pending: false,
            request_id: None,
            error: None,
            cancelled: false,
            command: None,
        };

        if auto_send && !self.inline_chat.input.trim().is_empty() {
            self.submit_inline_chat(cx);
        }
        cx.notify();
    }

    fn record_inline_chat_request(&mut self, request_id: i64) {
        if self.inline_chat_request_ids.len() >= MAX_INLINE_KNOWN_REQUESTS {
            let drop = self.inline_chat_request_ids.len() + 1 - MAX_INLINE_KNOWN_REQUESTS;
            self.inline_chat_request_ids.drain(..drop);
        }
        self.inline_chat_request_ids.push(request_id);
    }

    /// True for the in-flight inline request and for recent inline requests
    /// whose late events still arrive after done/cancel/close.
    pub(super) fn is_inline_chat_request(&self, request_id: i64) -> bool {
        self.inline_chat.request_id == Some(request_id)
            || self.inline_chat_request_ids.contains(&request_id)
    }

    /// Submit the current inline input to the selected editor participant.
    /// Errors stay local to the inline card; the global status bar is untouched.
    pub fn submit_inline_chat(&mut self, cx: &mut Context<Self>) {
        if self.inline_chat.pending {
            return;
        }
        let raw = self.inline_chat.input.trim().to_string();
        if raw.is_empty() {
            return;
        }
        let Some(idx) = self.active.filter(|&idx| idx < self.docs.len()) else {
            self.inline_chat.error = Some("No active editor for inline chat".to_string());
            self.inline_chat.pending = false;
            cx.notify();
            return;
        };
        if self.inline_chat.doc_path.is_none()
            || self.inline_chat.doc_path != self.inline_doc_key(idx)
        {
            self.inline_chat.error =
                Some("Inline chat target editor is no longer active".to_string());
            self.inline_chat.pending = false;
            cx.notify();
            return;
        }

        let participants = self.chat_inline_participants();
        if participants.is_empty() {
            self.inline_chat.error = Some(
                "No inline chat participants are available. Install an extension that contributes an inline chat participant."
                    .to_string(),
            );
            self.inline_chat.pending = false;
            self.inline_chat.request_id = None;
            cx.notify();
            return;
        }
        let participant = self
            .inline_chat
            .participant
            .clone()
            .filter(|id| {
                !id.is_empty() && participants.iter().any(|p| p.id == *id)
            })
            .or_else(|| preferred_inline_participant_id(&participants))
            .unwrap_or_default();
        self.inline_chat.participant = Some(participant.clone());
        let commands = participants
            .iter()
            .find(|p| p.id == participant)
            .map(|p| p.commands.clone())
            .unwrap_or_default();
        let (command, prompt) = parse_inline_prompt(&raw, &commands);

        let context = {
            let open = &self.docs[idx];
            let doc = &open.doc;
            let path = doc
                .path
                .clone()
                .unwrap_or_else(|| inline_chat_doc_key(open));
            let language_id = doc
                .language
                .lsp_id()
                .unwrap_or("plaintext")
                .to_string();
            let text = doc.text();
            let version = doc.version as i64;
            let selection = Some(Self::ext_selection_of(doc));
            let last_line = doc.line_count().saturating_sub(1);
            let last_col = doc.line_len(last_line);
            let whole_range = Some(ExtRange {
                start: ExtPosition::new(0, 0),
                end: Self::ext_position_of(doc, Position::new(last_line, last_col)),
            });
            ExtChatEditorContext {
                path,
                language_id,
                text,
                version,
                selection,
                whole_range,
            }
        };

        let Some(host) = self.exthost.clone() else {
            self.inline_chat.error = Some("Extension host is not running".to_string());
            self.inline_chat.pending = false;
            self.inline_chat.request_id = None;
            self.inline_chat.command = command;
            cx.notify();
            return;
        };
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        if host.send_chat_request_in_editor(
            request_id,
            &participant,
            command.as_deref(),
            &prompt,
            context,
        ) {
            self.record_inline_chat_request(request_id);
            self.inline_chat.pending = true;
            self.inline_chat.request_id = Some(request_id);
            self.inline_chat.cancelled = false;
            self.inline_chat.error = None;
            self.inline_chat.parts.clear();
            self.inline_chat.followups.clear();
            self.inline_chat.command = command;
            self.inline_chat.input.clear();
        } else {
            self.inline_chat.pending = false;
            self.inline_chat.request_id = None;
            self.inline_chat.error = Some("Failed to send chat request".to_string());
            self.inline_chat.command = command;
        }
        cx.notify();
    }

    pub(super) fn on_inline_chat_part(&mut self, request_id: i64, part: ExtChatPart) {
        if !(self.inline_chat.open && self.inline_chat.request_id == Some(request_id)) {
            return;
        }
        let Some(mut part) = validated_chat_part(part) else {
            return;
        };
        if is_chat_edit_kind(&part.kind) {
            if self.inline_chat.parts.len() >= MAX_CHAT_PARTS {
                return;
            }
            let (base_versions, base_instances) = self.capture_chat_edit_snapshot(
                &part.edits,
                &part.file_operations,
            );
            part.base_versions = base_versions;
            part.base_instances = base_instances;
            self.chat_edit_counter = self.chat_edit_counter.saturating_add(1);
            part.edit_id = Some(self.chat_edit_counter);
            part.edit_status = ChatEditStatus::Pending;
            part.edit_error = None;
        }
        match part.kind.as_str() {
            "markdown" => {
                if let Some(last) = self
                    .inline_chat
                    .parts
                    .last_mut()
                    .filter(|part| part.kind == "markdown")
                {
                    last.append_markdown(&part.text);
                } else if self.inline_chat.parts.len() < MAX_CHAT_PARTS {
                    self.inline_chat.parts.push(part);
                }
            }
            "progress" => {
                if let Some(last) = self
                    .inline_chat
                    .parts
                    .last_mut()
                    .filter(|part| part.kind == "progress")
                {
                    if last.text != part.text {
                        last.text = part.text;
                    }
                } else if self.inline_chat.parts.len() < MAX_CHAT_PARTS {
                    self.inline_chat.parts.push(part);
                }
            }
            _ => {
                if self.inline_chat.parts.len() < MAX_CHAT_PARTS {
                    self.inline_chat.parts.push(part);
                }
            }
        }
    }

    pub(super) fn on_inline_chat_followups(
        &mut self,
        request_id: i64,
        items: Vec<ExtChatFollowup>,
    ) {
        if !(self.inline_chat.open && self.inline_chat.request_id == Some(request_id)) {
            return;
        }
        self.inline_chat.followups = items
            .into_iter()
            .take(MAX_CHAT_FOLLOWUPS)
            .map(ChatFollowup::from)
            .collect();
    }

    pub(super) fn on_inline_chat_done(
        &mut self,
        request_id: i64,
        ok: bool,
        error: Option<String>,
        cancelled: bool,
    ) {
        if !(self.inline_chat.open && self.inline_chat.request_id == Some(request_id)) {
            return;
        }
        self.inline_chat.pending = false;
        self.inline_chat.request_id = None;
        if cancelled {
            self.inline_chat.cancelled = true;
            transition_pending_chat_edits(
                &mut self.inline_chat.parts,
                ChatEditStatus::Cancelled,
                None,
            );
            let already_cancelled = self
                .inline_chat
                .parts
                .last()
                .is_some_and(|part| part.kind == "progress" && part.text == "Cancelled");
            if !already_cancelled && self.inline_chat.parts.len() < MAX_CHAT_PARTS {
                self.inline_chat
                    .parts
                    .push(ChatPart::from_text("progress", "Cancelled"));
            }
            self.inline_chat.followups.clear();
        } else if !ok {
            let error = error.unwrap_or_else(|| "Chat request failed".to_string());
            let bounded = bound_chat_bytes(&error, MAX_CHAT_ERROR_BYTES);
            transition_pending_chat_edits(
                &mut self.inline_chat.parts,
                ChatEditStatus::Failed,
                Some(&bounded),
            );
            self.inline_chat.error = Some(bounded);
            self.inline_chat.cancelled = false;
            self.inline_chat.followups.clear();
        } else {
            self.inline_chat.error = None;
            self.inline_chat.cancelled = false;
        }
    }

    /// Stop button: cancel an in-flight request while keeping the card open
    /// for the cancelled result; when idle, close the session.
    pub fn cancel_inline_chat(&mut self, cx: &mut Context<Self>) {
        if self.inline_chat.pending {
            if let Some(id) = self.inline_chat.request_id {
                if let Some(host) = &self.exthost {
                    host.cancel_chat(id);
                }
            }
            cx.notify();
        } else {
            self.close_inline_chat(cx);
        }
    }

    /// Close the inline card and restore editor focus. A pending request is
    /// cancelled best-effort first; late events are still swallowed.
    pub fn close_inline_chat(&mut self, cx: &mut Context<Self>) {
        self.close_inline_chat_state();
        cx.notify();
    }

    pub(super) fn close_inline_chat_state(&mut self) {
        if self.inline_chat.pending {
            if let Some(id) = self.inline_chat.request_id {
                if let Some(host) = &self.exthost {
                    host.cancel_chat(id);
                }
            }
        }
        self.inline_chat = InlineChatState::default();
        if self.focus == FocusArea::InlineChat {
            self.focus = FocusArea::Editor;
        }
    }

    pub(super) fn inline_chat_key(
        &mut self,
        e: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        match key {
            "Escape" => {
                self.close_inline_chat(cx);
                return;
            }
            "Return" | "KP_Enter" => {
                if mods.shift {
                    push_bounded_chat_input(&mut self.inline_chat.input, "\n");
                } else if !self.inline_chat.pending
                    && !self.inline_chat.input.trim().is_empty()
                {
                    self.submit_inline_chat(cx);
                }
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    delete_word_backward(&mut self.inline_chat.input);
                } else {
                    self.inline_chat.input.pop();
                }
            }
            "Delete" if mods.control => {
                delete_word_forward(&mut self.inline_chat.input);
            }
            "space" => {
                if !mods.control && !mods.alt {
                    push_bounded_chat_input(&mut self.inline_chat.input, " ");
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            push_bounded_chat_input(&mut self.inline_chat.input, ch);
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    /// Render the inline chat overlay card for one viewport when it belongs
    /// to this active document/group. Returns `None` when closed or hidden.
    pub(super) fn render_inline_chat_card(
        &mut self,
        idx: usize,
        group: usize,
        focused_group: bool,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if !self.inline_chat.open
            || !focused_group
            || self.active != Some(idx)
            || self.inline_chat.group != group
        {
            return None;
        }
        let doc_key = self.inline_doc_key(idx)?;
        if self.inline_chat.doc_path.as_ref() != Some(&doc_key) {
            return None;
        }
        let vp_w = self.geom.vp_w;
        let vp_h = self.geom.vp_h;
        let gutter_w = self.gutter_w;
        let scroll_x = self.docs[idx].scroll_x;
        let scroll_y = self.docs[idx].scroll_y;
        let row = {
            let open = &self.docs[idx];
            let doc = &open.doc;
            let pos = doc.clamp_pos(
                self.inline_chat
                    .position
                    .unwrap_or_else(|| doc.cursor()),
            );
            open.wrap
                .as_ref()
                .and_then(|wrap| wrap.row_of_position(pos.line, pos.col))
                .map(|(row, _)| row)
                .unwrap_or(pos.line)
        };
        let avail_w = (vp_w - 16.0).max(120.0);
        let width = INLINE_CARD_MAX_W
            .min(avail_w)
            .max(INLINE_CARD_MIN_W.min(avail_w));
        let raw_x = gutter_w + super::TEXT_PAD - scroll_x;
        let raw_y = (row as f32 + 1.0) * super::LINE_H - scroll_y + 4.0;
        let max_x = (vp_w - width - 8.0).max(8.0);
        let x = raw_x.clamp(8.0, max_x);
        let max_y = (vp_h - 160.0).max(8.0);
        let y = raw_y.clamp(8.0, max_y);

        let focused = self.focus == FocusArea::InlineChat;
        let pending = self.inline_chat.pending;
        let cancelled = self.inline_chat.cancelled;
        let command = self.inline_chat.command.clone();
        let error = self.inline_chat.error.clone();
        let input_text = self.inline_chat.input.clone();
        let input_empty = self.inline_chat.input.is_empty();
        let has_text = !self.inline_chat.input.trim().is_empty();
        let attachments: Vec<(usize, String, String)> = self
            .inline_chat
            .attachments
            .iter()
            .enumerate()
            .map(|(i, attachment)| {
                (
                    i,
                    attachment.clone(),
                    inline_attachment_label(attachment),
                )
            })
            .collect();
        let participants = self.chat_inline_participants();
        let selected = self
            .inline_chat
            .participant
            .as_deref()
            .and_then(|id| participants.iter().find(|participant| participant.id == id));
        let participant_name = selected
            .map(|participant| {
                if !participant.full_name.trim().is_empty() {
                    participant.full_name.clone()
                } else if !participant.name.trim().is_empty() {
                    participant.name.clone()
                } else {
                    participant.id.clone()
                }
            })
            .unwrap_or_else(|| "Inline Chat".to_string());
        let short_name = selected
            .map(|participant| {
                if !participant.name.trim().is_empty() {
                    participant.name.clone()
                } else {
                    participant.id.clone()
                }
            })
            .unwrap_or_else(|| "Inline Chat".to_string());
        let status = if pending {
            "Thinking…".to_string()
        } else if cancelled {
            "Cancelled".to_string()
        } else if let Some(command) = &command {
            format!("/{command}")
        } else if selected.is_some() {
            format!("@{short_name}")
        } else {
            "Inline Chat".to_string()
        };

        let card_class = if focused {
            "inline-chat-card focused"
        } else {
            "inline-chat-card"
        };
        let mut card = div()
            .id("inline-chat-card")
            .class(card_class)
            .left(px(x))
            .top(px(y))
            .w(px(width))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.focus = FocusArea::InlineChat;
                    cx.notify();
                }),
            );

        let mut header = div()
            .class("inline-chat-header")
            .child(
                span()
                    .class("inline-chat-participant")
                    .child(participant_name),
            );
        if pending {
            header = header.child(div().class("inline-chat-spinner"));
        }
        header = header.child(span().class("inline-chat-status").child(status));
        card = card.child(header);

        if !attachments.is_empty() {
            let mut chips = div().class("inline-chat-attachments");
            for (i, attachment, label) in attachments {
                chips = chips.child(
                    div()
                        .id(format!("inline-chat-attachment-{i}"))
                        .class("inline-chat-attachment")
                        .title(attachment)
                        .child(label),
                );
            }
            card = card.child(chips);
        }

        let show_transcript = !self.inline_chat.parts.is_empty()
            || error.is_some()
            || pending;
        if show_transcript {
            let mut transcript = div().class("inline-chat-transcript");
            let workspace_root = self.workspace.root.as_deref();
            for (i, part) in self.inline_chat.parts.iter_mut().enumerate() {
                transcript = transcript.child(render_chat_part(
                    format!("inline-chat-part-{i}"),
                    part,
                    "inline-chat-markdown",
                    workspace_root,
                    cx,
                ));
            }
            if pending {
                transcript = transcript.child(
                    div()
                        .id("inline-chat-pending")
                        .class("chat-pending")
                        .child(div().class("inline-chat-spinner"))
                        .child(span().class("chat-pending-label").child("Thinking")),
                );
            }
            if let Some(error) = &error {
                transcript = transcript.child(
                    div()
                        .id("inline-chat-error")
                        .class("chat-error")
                        .child(icons::icon(icons::ERROR).class("chat-error-icon"))
                        .child(span().class("chat-error-text").child(error.clone())),
                );
            }
            card = card.child(transcript);
        }

        let input_class = if focused && input_empty {
            "inline-chat-input focused empty"
        } else if focused {
            "inline-chat-input focused"
        } else if input_empty {
            "inline-chat-input empty"
        } else {
            "inline-chat-input"
        };
        let mut input = div()
            .id("inline-chat-input")
            .class(input_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.focus = FocusArea::InlineChat;
                    cx.notify();
                }),
            );
        if input_empty {
            input = input.child(
                span()
                    .class("inline-chat-placeholder")
                    .child("Describe what to change…"),
            );
        } else {
            input = input.child(input_text);
        }
        if focused {
            input = input.child(span().class("inline-chat-caret").child(""));
        }
        let input_row = div()
            .class("inline-chat-input-row")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.focus = FocusArea::InlineChat;
                    cx.notify();
                }),
            )
            .child(input);
        card = card.child(input_row);

        let hint = if pending {
            "Esc to cancel and close"
        } else {
            "Enter to send · Esc to close"
        };
        let mut actions = div()
            .class("inline-chat-actions")
            .child(span().class("inline-chat-hint").child(hint));
        let (cancel_class, cancel_title, cancel_label) = if pending {
            ("inline-chat-button danger", "Stop", "Stop")
        } else {
            ("inline-chat-button", "Close", "Close")
        };
        actions = actions.child(
            div()
                .id("inline-chat-cancel")
                .class(cancel_class)
                .title(cancel_title)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.focus = FocusArea::InlineChat;
                        this.cancel_inline_chat(cx);
                    }),
                )
                .child(cancel_label),
        );
        let send_class = if has_text && !pending {
            "inline-chat-button primary"
        } else {
            "inline-chat-button primary disabled"
        };
        actions = actions.child(
            div()
                .id("inline-chat-send")
                .class(send_class)
                .title("Send")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.focus = FocusArea::InlineChat;
                        this.submit_inline_chat(cx);
                        cx.notify();
                    }),
                )
                .child(icons::icon(icons::SEND))
                .child(span().child("Send")),
        );
        card = card.child(actions);

        Some(card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::exthost::ExtHostEvent;
    use crate::workbench::{ChatMessage, ChatRole};

    fn participant(id: &str, name: &str, full_name: &str, commands: &[&str]) -> ChatParticipantEntry {
        ChatParticipantEntry {
            id: id.to_string(),
            name: name.to_string(),
            full_name: full_name.to_string(),
            description: String::new(),
            extension: None,
            extension_name: "Acme".to_string(),
            commands: commands.iter().map(|c| c.to_string()).collect(),
            is_default: false,
            locations: vec!["editor".to_string()],
            modes: Vec::new(),
        }
    }

    #[test]
    fn inline_participant_prefers_copilot_editor_ids() {
        let others = vec![participant("acme.inline", "inline", "Inline", &[])];
        assert_eq!(
            preferred_inline_participant_id(&others).as_deref(),
            Some("acme.inline")
        );
        let with_session = vec![
            participant("acme.inline", "inline", "Inline", &[]),
            participant("github.copilot.editingSession", "session", "Session", &[]),
        ];
        assert_eq!(
            preferred_inline_participant_id(&with_session).as_deref(),
            Some("github.copilot.editingSession")
        );
        let with_editor = vec![
            participant("acme.inline", "inline", "Inline", &[]),
            participant("github.copilot.editingSession", "session", "Session", &[]),
            participant("Copilot.EditingSessionEditor", "editor", "Editor", &[]),
        ];
        assert_eq!(
            preferred_inline_participant_id(&with_editor).as_deref(),
            Some("Copilot.EditingSessionEditor")
        );
        let exact = vec![
            participant("Copilot.EditingSessionEditor", "editor", "Editor", &[]),
            participant("github.copilot.editingSessionEditor", "exact", "Exact", &[]),
        ];
        assert_eq!(
            preferred_inline_participant_id(&exact).as_deref(),
            Some("github.copilot.editingSessionEditor")
        );
        assert_eq!(preferred_inline_participant_id(&[]), None);
    }

    #[test]
    fn inline_slash_command_only_uses_declared_commands() {
        let commands = vec!["generate".to_string(), "explain".to_string()];
        assert_eq!(
            parse_inline_prompt("/generate add tests", &commands),
            (Some("generate".to_string()), "add tests".to_string())
        );
        assert_eq!(
            parse_inline_prompt("/generate   keep spacing", &commands),
            (Some("generate".to_string()), "keep spacing".to_string())
        );
        assert_eq!(
            parse_inline_prompt("/unknown do not strip", &commands),
            (None, "/unknown do not strip".to_string())
        );
        assert_eq!(
            parse_inline_prompt("/generate", &commands),
            (Some("generate".to_string()), String::new())
        );
        assert_eq!(
            parse_inline_prompt("plain prompt", &commands),
            (None, "plain prompt".to_string())
        );
    }

    #[test]
    fn inline_attachments_are_bounded_and_labeled() {
        let huge = "x".repeat(MAX_CHAT_FIELD_BYTES * 2);
        let mut input: Vec<String> = (0..20).map(|i| format!("file-{i}.rs")).collect();
        input.push(huge);
        let bounded = bound_inline_attachments(input);
        assert_eq!(bounded.len(), MAX_INLINE_ATTACHMENTS);
        assert!(bounded.iter().all(|item| item.len() <= MAX_CHAT_FIELD_BYTES));
        assert_eq!(
            inline_attachment_label("file:///workspace/src/lib.rs"),
            "lib.rs"
        );
        assert_eq!(inline_attachment_label("selection"), "selection");
        assert!(inline_attachment_label(&"y".repeat(1024)).len() <= 256);
    }

    #[test]
    fn inline_state_default_is_closed() {
        let state = InlineChatState::default();
        assert!(!state.open);
        assert!(!state.pending);
        assert!(state.request_id.is_none());
        assert!(state.doc_path.is_none());
        assert!(state.parts.is_empty());
        assert!(state.attachments.is_empty());
    }

    fn inline_edit_part(path: &std::path::Path) -> ExtChatPart {
        ExtChatPart {
            kind: "textEdit".to_string(),
            uri: Some(format!("file://{}", path.display())),
            edits: vec![crate::services::exthost::ExtWorkspaceTextEdit {
                path: path.to_path_buf(),
                start: ExtPosition::new(0, 0),
                end: ExtPosition::new(0, 2),
                text: "pub ".to_string(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn inline_edit_done_and_errors_stay_local_to_inline_chat() {
        let cfg = std::env::temp_dir().join(format!(
            "bucode-inline-edit-local-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cfg);
        std::fs::create_dir_all(&cfg).unwrap();
        let path = PathBuf::from("/tmp/bucode-inline-edit-local/demo.rs");
        let mut wb = Workbench::new_with_config(None, Some(cfg.clone()));
        wb.inline_chat.open = true;
        wb.inline_chat.request_id = Some(21);
        wb.inline_chat.pending = true;
        wb.status_message = Some("global status stays".to_string());
        wb.on_inline_chat_part(21, inline_edit_part(&path));
        assert_eq!(wb.inline_chat.parts.len(), 1);
        assert!(wb.inline_chat.parts[0].edit_id.is_some());
        assert_eq!(wb.status_message.as_deref(), Some("global status stays"));

        wb.on_inline_chat_done(21, false, Some("inline backend error".to_string()), false);
        assert!(wb.inline_chat.request_id.is_none());
        assert_eq!(wb.inline_chat.parts[0].edit_status, ChatEditStatus::Failed);
        assert_eq!(
            wb.inline_chat.parts[0].edit_error.as_deref(),
            Some("inline backend error")
        );
        assert_eq!(wb.status_message.as_deref(), Some("global status stays"));

        // Cancel only transitions pending cards and leaves a prior decision.
        wb.inline_chat.open = true;
        wb.inline_chat.request_id = Some(22);
        wb.inline_chat.pending = true;
        wb.inline_chat.parts.clear();
        wb.on_inline_chat_part(22, inline_edit_part(&path));
        wb.on_inline_chat_part(22, inline_edit_part(&path));
        assert_eq!(wb.inline_chat.parts.len(), 2);
        wb.inline_chat.parts[0].edit_status = ChatEditStatus::Applied;
        wb.on_inline_chat_done(22, true, None, true);
        assert_eq!(wb.inline_chat.parts[0].edit_status, ChatEditStatus::Applied);
        assert_eq!(
            wb.inline_chat.parts[1].edit_status,
            ChatEditStatus::Cancelled
        );
        assert_eq!(wb.status_message.as_deref(), Some("global status stays"));
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn inline_edit_apply_reject_do_not_touch_global_status() {
        let cfg = std::env::temp_dir().join(format!(
            "bucode-inline-edit-apply-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cfg);
        let root = cfg.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let file = root.join("demo.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let config = cfg.join("config");
        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(900.0), px(650.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(Some(&root), Some(config.clone())))
                })
                .unwrap();
            h.root()
                .update(cx, |wb, cx| {
                    wb.load_file(&file);
                    wb.status_message = Some("global status stays".to_string());
                    wb.inline_chat.open = true;
                    wb.inline_chat.request_id = Some(31);
                    wb.inline_chat.pending = true;
                    wb.on_inline_chat_part(31, inline_edit_part(&file));
                    let id = wb.inline_chat.parts[0].edit_id.unwrap();
                    wb.apply_chat_edit(id, cx);
                    assert_eq!(
                        wb.inline_chat.parts[0].edit_status,
                        ChatEditStatus::Applied
                    );
                    assert_eq!(wb.docs[0].doc.text(), "pub  main() {}\n");
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("global status stays")
                    );

                    wb.inline_chat.request_id = Some(32);
                    wb.inline_chat.pending = true;
                    wb.inline_chat.parts.clear();
                    wb.on_inline_chat_part(32, inline_edit_part(&file));
                    let reject_id = wb.inline_chat.parts[0].edit_id.unwrap();
                    wb.reject_chat_edit(reject_id, cx);
                    assert_eq!(
                        wb.inline_chat.parts[0].edit_status,
                        ChatEditStatus::Rejected
                    );
                    wb.on_inline_chat_done(32, true, None, false);
                    assert_eq!(
                        wb.inline_chat.parts[0].edit_status,
                        ChatEditStatus::Rejected
                    );
                    assert_eq!(wb.docs[0].doc.text(), "pub  main() {}\n");
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("global status stays")
                    );
                });
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn inline_evicted_request_late_done_does_not_touch_panel_or_status() {
        let cfg = std::env::temp_dir().join(format!(
            "bucode-inline-evict-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cfg);
        std::fs::create_dir_all(&cfg).unwrap();
        let config = cfg.join("config");
        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(900.0), px(650.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(None, Some(config.clone())))
                })
                .unwrap();
            h.root()
                .update(cx, |wb, cx| {
                    let base = 5000i64;
                    for offset in 0..=MAX_INLINE_KNOWN_REQUESTS as i64 {
                        wb.record_inline_chat_request(base + offset);
                    }
                    let evicted = base;
                    let newest = base + MAX_INLINE_KNOWN_REQUESTS as i64;
                    assert!(!wb.is_inline_chat_request(evicted));
                    assert!(wb.is_inline_chat_request(newest));

                    wb.inline_chat.open = true;
                    wb.inline_chat.request_id = Some(newest);
                    wb.inline_chat.pending = true;
                    wb.inline_chat
                        .parts
                        .push(ChatPart::from_text("markdown", "inline stays"));
                    wb.chat_messages.push(ChatMessage {
                        role: ChatRole::Assistant,
                        participant: Some("acme.chat".to_string()),
                        command: None,
                        parts: vec![ChatPart::from_text("markdown", "panel stays")],
                        pending: true,
                        request_id: Some(7),
                        error: None,
                        followups: Vec::new(),
                    });
                    wb.chat_active_request = Some(7);
                    wb.status_message = Some("global status stays".to_string());

                    wb.on_exthost_event(
                        ExtHostEvent::ChatDone {
                            request_id: evicted,
                            ok: false,
                            error: Some("late inline failure".to_string()),
                            cancelled: true,
                            metadata: serde_json::Value::Null,
                        },
                        cx,
                    );

                    // After eviction the late inline done falls through to
                    // panel routing, matches no panel request, and is inert.
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("global status stays")
                    );
                    assert_eq!(wb.chat_messages.len(), 1);
                    assert!(wb.chat_messages[0].pending);
                    assert_eq!(wb.chat_messages[0].parts[0].text, "panel stays");
                    assert_eq!(wb.chat_active_request, Some(7));
                    assert!(wb.inline_chat.open);
                    assert_eq!(wb.inline_chat.request_id, Some(newest));
                    assert!(wb.inline_chat.pending);
                    assert_eq!(wb.inline_chat.parts[0].text, "inline stays");

                    // A matched panel completion still updates panel state and
                    // the status message.
                    wb.on_exthost_event(
                        ExtHostEvent::ChatDone {
                            request_id: 7,
                            ok: true,
                            error: None,
                            cancelled: true,
                            metadata: serde_json::Value::Null,
                        },
                        cx,
                    );
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("Chat request cancelled")
                    );
                    assert!(!wb.chat_messages[0].pending);
                    assert!(wb.chat_messages[0]
                        .parts
                        .iter()
                        .any(|part| part.kind == "progress" && part.text == "Cancelled"));
                    assert_eq!(wb.chat_active_request, None);
                });
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }
}
