//! Chat panel: extension-contributed chat participants, their streaming
//! responses, follow-up suggestions, and the input row.

use blenderui::prelude::*;

use crate::services::exthost::{ExtChatFollowup, ExtChatPart};

use super::icons;
use super::{FocusArea, PanelTab, Workbench, delete_word_backward, delete_word_forward};

const MAX_CHAT_MESSAGES: usize = 200;
const MAX_CHAT_PARTS: usize = 256;
const MAX_CHAT_FOLLOWUPS: usize = 16;
const MAX_CHAT_PART_TEXT_BYTES: usize = 256 * 1024;
const MAX_CHAT_FIELD_BYTES: usize = 4 * 1024;
const MAX_CHAT_ARGS: usize = 64;
const MAX_CHAT_ARGS_BYTES: usize = 16 * 1024;
const MAX_CHAT_INPUT_BYTES: usize = 64 * 1024;
const MAX_CHAT_ERROR_BYTES: usize = 4 * 1024;

fn bound_chat_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    const MARKER: &str = "… [truncated]";
    let mut end = max_bytes.saturating_sub(MARKER.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + MARKER.len());
    out.push_str(&text[..end]);
    out.push_str(MARKER);
    out
}

fn bound_chat_text(text: &str) -> String {
    bound_chat_bytes(text, MAX_CHAT_PART_TEXT_BYTES)
}

fn bound_chat_field(text: &str) -> String {
    bound_chat_bytes(text, MAX_CHAT_FIELD_BYTES)
}

fn bound_chat_field_opt(text: Option<String>) -> Option<String> {
    text.map(|value| bound_chat_field(&value))
}

fn bound_chat_args(args: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    for arg in args.into_iter().take(MAX_CHAT_ARGS) {
        let len = serde_json::to_string(&arg)
            .map(|text| text.len())
            .unwrap_or(usize::MAX);
        if bytes.saturating_add(len) > MAX_CHAT_ARGS_BYTES {
            break;
        }
        bytes = bytes.saturating_add(len);
        kept.push(arg);
    }
    kept
}

fn push_bounded_chat_input(input: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    if input.len() >= MAX_CHAT_INPUT_BYTES {
        return;
    }
    let mut room = (MAX_CHAT_INPUT_BYTES - input.len()).min(text.len());
    while room > 0 && !text.is_char_boundary(room) {
        room -= 1;
    }
    input.push_str(&text[..room]);
}

fn append_bounded_chat_text(target: &mut String, text: &str) {
    if target.len() >= MAX_CHAT_PART_TEXT_BYTES {
        return;
    }
    if target.len() + text.len() <= MAX_CHAT_PART_TEXT_BYTES {
        target.push_str(text);
        return;
    }
    const MARKER: &str = "… [truncated]";
    let mut end = (MAX_CHAT_PART_TEXT_BYTES - target.len()).min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    // Leave room for the marker by trimming the existing tail if necessary.
    target.push_str(&text[..end]);
    if target.len() + MARKER.len() > MAX_CHAT_PART_TEXT_BYTES {
        let mut keep = MAX_CHAT_PART_TEXT_BYTES.saturating_sub(MARKER.len());
        while keep > 0 && !target.is_char_boundary(keep) {
            keep -= 1;
        }
        target.truncate(keep);
    }
    target.push_str(MARKER);
}

fn push_chat_message(queue: &mut Vec<ChatMessage>, msg: ChatMessage) {
    if queue.len() >= MAX_CHAT_MESSAGES {
        let drop = queue.len() + 1 - MAX_CHAT_MESSAGES;
        queue.drain(..drop);
    }
    queue.push(msg);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, Default)]
pub struct ChatPart {
    pub kind: String,
    pub text: String,
    pub uri: Option<String>,
    pub language: Option<String>,
    pub command: Option<String>,
    pub args: Vec<serde_json::Value>,
}

impl From<ExtChatPart> for ChatPart {
    fn from(part: ExtChatPart) -> Self {
        ChatPart {
            kind: bound_chat_field(&part.kind),
            text: bound_chat_text(&part.text),
            uri: bound_chat_field_opt(part.uri),
            language: bound_chat_field_opt(part.language),
            command: bound_chat_field_opt(part.command),
            args: bound_chat_args(part.args),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ChatFollowup {
    pub prompt: String,
    pub title: String,
    pub participant: Option<String>,
    pub command: Option<String>,
}

impl From<ExtChatFollowup> for ChatFollowup {
    fn from(item: ExtChatFollowup) -> Self {
        ChatFollowup {
            prompt: bound_chat_text(&item.prompt),
            title: bound_chat_field(&item.title),
            participant: bound_chat_field_opt(item.participant),
            command: bound_chat_field_opt(item.command),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub participant: Option<String>,
    pub command: Option<String>,
    pub parts: Vec<ChatPart>,
    pub pending: bool,
    pub request_id: Option<i64>,
    pub error: Option<String>,
    pub followups: Vec<ChatFollowup>,
}

impl ChatMessage {
    fn user(prompt: &str, command: Option<String>) -> ChatMessage {
        ChatMessage {
            role: ChatRole::User,
            participant: None,
            command: bound_chat_field_opt(command),
            parts: vec![ChatPart {
                kind: "markdown".to_string(),
                text: bound_chat_text(prompt),
                ..Default::default()
            }],
            pending: false,
            request_id: None,
            error: None,
            followups: Vec::new(),
        }
    }

    fn assistant(participant: String, command: Option<String>, request_id: i64) -> ChatMessage {
        ChatMessage {
            role: ChatRole::Assistant,
            participant: Some(bound_chat_field(&participant)),
            command: bound_chat_field_opt(command),
            parts: Vec::new(),
            pending: true,
            request_id: Some(request_id),
            error: None,
            followups: Vec::new(),
        }
    }
}

/// One selectable chat participant contributed by an enabled extension.
#[derive(Clone, Debug)]
pub struct ChatParticipantEntry {
    pub id: String,
    pub name: String,
    pub full_name: String,
    pub description: String,
    pub extension: Option<String>,
    pub commands: Vec<String>,
}

impl Workbench {
    pub fn chat_participants(&self) -> Vec<ChatParticipantEntry> {
        let mut out = Vec::new();
        for ext in self.extensions.iter().filter(|ext| ext.enabled) {
            for participant in &ext.chat_participants {
                if participant.id.is_empty() {
                    continue;
                }
                out.push(ChatParticipantEntry {
                    id: participant.id.clone(),
                    name: if participant.name.is_empty() {
                        participant.id.clone()
                    } else {
                        participant.name.clone()
                    },
                    full_name: if participant.full_name.is_empty() {
                        participant.name.clone()
                    } else {
                        participant.full_name.clone()
                    },
                    description: participant.description.clone(),
                    extension: participant.extension.clone(),
                    commands: participant
                        .commands
                        .iter()
                        .map(|command| command.name.clone())
                        .collect(),
                });
            }
        }
        out
    }

    pub fn chat_selected_participant_id(&self) -> String {
        let available = self.chat_participants();
        if let Some(selected) = &self.chat_participant {
            if available.iter().any(|p| &p.id == selected) {
                return selected.clone();
            }
        }
        available.first().map(|p| p.id.clone()).unwrap_or_default()
    }

    pub(super) fn sync_chat_participants(&mut self) {
        let available = self.chat_participants();
        let valid = self
            .chat_participant
            .as_ref()
            .is_some_and(|selected| available.iter().any(|p| &p.id == selected));
        if !valid {
            self.chat_participant = available.first().map(|p| p.id.clone());
        }
    }

    pub(super) fn reset_chat_state(&mut self) {
        self.chat_messages.clear();
        self.chat_input.clear();
        self.chat_active_request = None;
        self.chat_participant = None;
    }

    pub(super) fn chat_open(&mut self, cx: &mut Context<Self>) {
        self.panel_visible = true;
        self.panel_tab = PanelTab::Chat;
        self.focus = FocusArea::Chat;
        cx.notify();
    }

    fn chat_participant_label(&self, id: &str) -> String {
        self.extensions
            .iter()
            .filter(|ext| ext.enabled)
            .flat_map(|ext| ext.chat_participants.iter())
            .find(|p| p.id == id)
            .map(|p| {
                if !p.full_name.is_empty() {
                    p.full_name.clone()
                } else if !p.name.is_empty() {
                    p.name.clone()
                } else {
                    id.to_string()
                }
            })
            .unwrap_or_else(|| id.to_string())
    }

    pub(super) fn submit_chat_input(&mut self, cx: &mut Context<Self>) {
        let raw = self.chat_input.trim().to_string();
        if raw.is_empty() {
            return;
        }
        // Reject before clearing so a busy request does not discard the user's draft.
        if self.chat_active_request.is_some() {
            self.status_message = Some("A chat request is already in progress".to_string());
            cx.notify();
            return;
        }
        self.chat_input.clear();
        let participant = self.chat_selected_participant_id();
        let mut command = None;
        let mut prompt = raw.clone();
        if let Some(rest) = raw.strip_prefix('/') {
            let mut split = rest.splitn(2, char::is_whitespace);
            let name = split.next().unwrap_or("").trim();
            if !name.is_empty() {
                let contributed = self
                    .chat_participants()
                    .into_iter()
                    .find(|p| p.id == participant)
                    .is_some_and(|p| p.commands.iter().any(|c| c == name));
                if contributed {
                    command = Some(name.to_string());
                    prompt = split.next().unwrap_or("").trim_start().to_string();
                }
            }
        }
        self.send_chat_prompt(participant, command, prompt, cx);
    }

    pub(super) fn send_chat_prompt(
        &mut self,
        participant: String,
        command: Option<String>,
        prompt: String,
        cx: &mut Context<Self>,
    ) {
        if self.chat_active_request.is_some() {
            self.status_message = Some("A chat request is already in progress".to_string());
            cx.notify();
            return;
        }
        push_chat_message(
            &mut self.chat_messages,
            ChatMessage::user(&prompt, command.clone()),
        );
        if participant.is_empty() {
            let mut msg = ChatMessage::assistant(String::new(), command, 0);
            msg.pending = false;
            msg.request_id = None;
            msg.error = Some(
                "No chat participants are available. Install an extension that contributes a chat participant."
                    .to_string(),
            );
            push_chat_message(&mut self.chat_messages, msg);
            self.status_message = Some("No chat participants available".to_string());
            cx.notify();
            return;
        }
        let Some(host) = self.exthost.clone() else {
            let mut msg = ChatMessage::assistant(participant, command, 0);
            msg.pending = false;
            msg.request_id = None;
            msg.error = Some("Extension host is not running".to_string());
            push_chat_message(&mut self.chat_messages, msg);
            self.status_message = Some("Extension host is not running".to_string());
            cx.notify();
            return;
        };
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        push_chat_message(
            &mut self.chat_messages,
            ChatMessage::assistant(participant.clone(), command.clone(), request_id),
        );
        if host.send_chat_request(
            request_id,
            &participant,
            command.as_deref(),
            &prompt,
        ) {
            self.chat_active_request = Some(request_id);
            self.status_message = Some(format!(
                "Chat request sent to @{}",
                self.chat_participant_label(&participant)
            ));
        } else {
            if let Some(msg) = self
                .chat_messages
                .iter_mut()
                .rev()
                .find(|m| m.request_id == Some(request_id))
            {
                msg.pending = false;
                msg.error = Some("Failed to send chat request".to_string());
            }
            self.status_message = Some("Failed to send chat request".to_string());
        }
        cx.notify();
    }

    pub(super) fn submit_chat_followup(
        &mut self,
        prompt: String,
        participant: Option<String>,
        command: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if prompt.trim().is_empty() {
            return;
        }
        let participant = participant
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| self.chat_selected_participant_id());
        self.send_chat_prompt(participant, command, prompt, cx);
    }

    pub(super) fn cancel_active_chat(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.chat_active_request else {
            return;
        };
        if let Some(host) = &self.exthost {
            host.cancel_chat(id);
            self.status_message = Some("Cancelling chat request…".to_string());
        }
        cx.notify();
    }

    pub(super) fn on_chat_part(&mut self, request_id: i64, part: ExtChatPart) {
        let part = ChatPart::from(part);
        let Some(msg) = self
            .chat_messages
            .iter_mut()
            .rev()
            .find(|m| m.role == ChatRole::Assistant && m.request_id == Some(request_id))
        else {
            return;
        };
        match part.kind.as_str() {
            "markdown" => {
                if let Some(last) = msg.parts.last_mut().filter(|p| p.kind == "markdown") {
                    append_bounded_chat_text(&mut last.text, &part.text);
                } else if msg.parts.len() < MAX_CHAT_PARTS {
                    msg.parts.push(part);
                }
            }
            "progress" => {
                if let Some(last) = msg.parts.last_mut().filter(|p| p.kind == "progress") {
                    last.text = part.text;
                } else if msg.parts.len() < MAX_CHAT_PARTS {
                    msg.parts.push(part);
                }
            }
            _ => {
                if msg.parts.len() < MAX_CHAT_PARTS {
                    msg.parts.push(part);
                }
            }
        }
    }

    pub(super) fn on_chat_followups(&mut self, request_id: i64, items: Vec<ExtChatFollowup>) {
        if let Some(msg) = self
            .chat_messages
            .iter_mut()
            .rev()
            .find(|m| m.role == ChatRole::Assistant && m.request_id == Some(request_id))
        {
            msg.followups = items
                .into_iter()
                .take(MAX_CHAT_FOLLOWUPS)
                .map(ChatFollowup::from)
                .collect();
        }
    }

    pub(super) fn on_chat_done(
        &mut self,
        request_id: i64,
        ok: bool,
        error: Option<String>,
        cancelled: bool,
    ) {
        if let Some(msg) = self
            .chat_messages
            .iter_mut()
            .rev()
            .find(|m| m.role == ChatRole::Assistant && m.request_id == Some(request_id))
        {
            msg.pending = false;
            if cancelled {
                if !msg
                    .parts
                    .last()
                    .is_some_and(|p| p.kind == "progress" && p.text == "Cancelled")
                    && msg.parts.len() < MAX_CHAT_PARTS
                {
                    msg.parts.push(ChatPart {
                        kind: "progress".to_string(),
                        text: "Cancelled".to_string(),
                        ..Default::default()
                    });
                }
                msg.followups.clear();
            } else if !ok {
                let error = error.unwrap_or_else(|| "Chat request failed".to_string());
                msg.error = Some(bound_chat_bytes(&error, MAX_CHAT_ERROR_BYTES));
                msg.followups.clear();
            }
        }
        if self.chat_active_request == Some(request_id) {
            self.chat_active_request = None;
        }
        if cancelled {
            self.status_message = Some("Chat request cancelled".to_string());
        }
    }

    pub(super) fn chat_key(
        &mut self,
        e: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        match key {
            "Escape" => {
                self.focus = FocusArea::Editor;
            }
            "Return" | "KP_Enter" => {
                if mods.shift {
                    push_bounded_chat_input(&mut self.chat_input, "\n");
                } else {
                    self.submit_chat_input(cx);
                }
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    delete_word_backward(&mut self.chat_input);
                } else {
                    self.chat_input.pop();
                }
            }
            "Delete" if mods.control => {
                delete_word_forward(&mut self.chat_input);
            }
            "space" => {
                if !mods.control && !mods.alt {
                    push_bounded_chat_input(&mut self.chat_input, " ");
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            push_bounded_chat_input(&mut self.chat_input, ch);
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    pub(super) fn render_chat_body(&mut self, cx: &mut Context<Self>) -> Div {
        let participants = self.chat_participants();
        let selected_id = self.chat_selected_participant_id();
        // Move the transcript out for the duration of rendering instead of
        // deep-cloning every part on each frame, then put it back before
        // returning.
        let messages = std::mem::take(&mut self.chat_messages);
        let active_request = self.chat_active_request;
        let focused = self.focus == FocusArea::Chat;

        let mut body = div().id("panel-body").class("panel-body panel-chat");

        if participants.is_empty() {
            body = body.child(
                div()
                    .class("chat-empty")
                    .child("No chat participants available. Extensions contribute participants to the chat panel."),
            );
        } else {
            let mut chips = div().id("chat-participants").class("chat-participants");
            for (i, participant) in participants.iter().enumerate() {
                let id = participant.id.clone();
                let active = participant.id == selected_id;
                let label = if participant.name.is_empty() {
                    participant.id.clone()
                } else {
                    participant.name.clone()
                };
                let class = if active {
                    "chat-participant-chip active"
                } else {
                    "chat-participant-chip"
                };
                let mut chip = div()
                    .id(format!("chat-participant-{i}"))
                    .class(class)
                    .title(if participant.description.is_empty() {
                        participant.full_name.clone()
                    } else {
                        participant.description.clone()
                    })
                    .child(format!("@{label}"));
                if active {
                    chip = chip.child(span().class("chat-participant-dot").child("●"));
                }
                chips = chips.child(chip.on_click(cx.listener(move |this, _, _, cx| {
                    this.chat_participant = Some(id.clone());
                    this.focus = FocusArea::Chat;
                    cx.notify();
                })));
            }
            body = body.child(chips);
        }

        let mut transcript = div().id("chat-transcript").class("chat-transcript");
        if messages.is_empty() {
            transcript = transcript.child(
                div()
                    .class("chat-empty")
                    .child("Start a conversation with a chat participant."),
            );
        }
        let skip = messages.len().saturating_sub(100);
        for (offset, msg) in messages.iter().skip(skip).enumerate() {
            let i = skip + offset;
            let is_user = msg.role == ChatRole::User;
            let who = if is_user {
                "You".to_string()
            } else {
                msg.participant
                    .as_deref()
                    .map(|id| format!("@{}", self.chat_participant_label(id)))
                    .unwrap_or_else(|| "Chat".to_string())
            };
            let role_class = if is_user { "user" } else { "assistant" };
            let mut row = div()
                .id(format!("chat-message-{i}"))
                .class(format!("chat-message chat-message-{role_class}"))
                .child(div().class("chat-message-header").child(who));
            if let Some(command) = &msg.command {
                row = row.child(
                    div()
                        .class("chat-message-command")
                        .child(format!("/{command}")),
                );
            }
            let mut content = div().class("chat-message-content");
            for (j, part) in msg.parts.iter().enumerate() {
                let part_id = format!("chat-part-{i}-{j}");
                match part.kind.as_str() {
                    "markdown" => {
                        content = content.child(
                            div()
                                .id(part_id)
                                .class("chat-markdown")
                                .child(part.text.clone()),
                        );
                    }
                    "progress" => {
                        content = content.child(
                            div()
                                .id(part_id)
                                .class("chat-progress")
                                .child(part.text.clone()),
                        );
                    }
                    "anchor" | "reference" => {
                        let uri = part.uri.clone().unwrap_or_default();
                        let label = if part.text.is_empty() {
                            uri.clone()
                        } else {
                            part.text.clone()
                        };
                        let entry = div()
                            .id(part_id)
                            .class(format!("chat-{}", part.kind))
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(path) =
                                    crate::services::lsp::path_from_uri(&uri)
                                {
                                    if !path.is_file() {
                                        this.status_message = Some(format!(
                                            "Cannot open {}: file not found",
                                            path.display()
                                        ));
                                    } else if let Some(allowed) =
                                        this.chat_reference_path_in_workspace(&path)
                                    {
                                        this.load_file(&allowed);
                                        this.focus = FocusArea::Editor;
                                    } else {
                                        this.status_message = Some(format!(
                                            "Cannot open {}: outside the workspace",
                                            path.display()
                                        ));
                                    }
                                } else if !uri.is_empty() {
                                    this.status_message = Some(format!("Reference: {uri}"));
                                }
                                cx.notify();
                            }));
                        content = content.child(entry);
                    }
                    "button" => {
                        let command = part.command.clone().unwrap_or_default();
                        let label = if part.text.is_empty() {
                            command.clone()
                        } else {
                            part.text.clone()
                        };
                        let args = part.args.clone();
                        let entry = div()
                            .id(part_id)
                            .class("chat-button")
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !command.is_empty() {
                                    this.run_extension_command_with_args(
                                        &command,
                                        args.clone(),
                                        cx,
                                    );
                                }
                                cx.notify();
                            }));
                        content = content.child(entry);
                    }
                    "filetree" => {
                        content = content.child(
                            div()
                                .id(part_id)
                                .class("chat-filetree")
                                .child(part.text.clone()),
                        );
                    }
                    _ => {
                        content = content.child(
                            div()
                                .id(part_id)
                                .class("chat-markdown")
                                .child(part.text.clone()),
                        );
                    }
                }
            }
            if msg.pending {
                content = content.child(
                    div()
                        .id(format!("chat-pending-{i}"))
                        .class("chat-progress chat-pending")
                        .child("Thinking…"),
                );
            }
            if let Some(error) = &msg.error {
                content = content.child(
                    div()
                        .id(format!("chat-error-{i}"))
                        .class("chat-error")
                        .child(error.clone()),
                );
            }
            row = row.child(content);

            if !msg.followups.is_empty() {
                let mut followups = div()
                    .id(format!("chat-followups-{i}"))
                    .class("chat-followups");
                let msg_participant = msg.participant.clone();
                let msg_command = msg.command.clone();
                for (j, followup) in msg.followups.iter().enumerate() {
                    let label = if followup.title.is_empty() {
                        followup.prompt.clone()
                    } else {
                        followup.title.clone()
                    };
                    let prompt = followup.prompt.clone();
                    let participant = followup
                        .participant
                        .clone()
                        .or_else(|| msg_participant.clone());
                    let command = followup.command.clone().or_else(|| msg_command.clone());
                    followups = followups.child(
                        div()
                            .id(format!("chat-followup-{i}-{j}"))
                            .class("chat-followup")
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.submit_chat_followup(
                                    prompt.clone(),
                                    participant.clone(),
                                    command.clone(),
                                    cx,
                                );
                            })),
                    );
                }
                row = row.child(followups);
            }
            transcript = transcript.child(row);
        }
        body = body.child(transcript);

        let selected_label = participants
            .iter()
            .find(|p| p.id == selected_id)
            .map(|p| {
                if p.name.is_empty() {
                    p.id.clone()
                } else {
                    p.name.clone()
                }
            })
            .ok_or_else(|| selected_id.clone())
            .unwrap_or_default();
        let mut input = span().class("chat-input");
        if self.chat_input.is_empty() {
            input = input.child(span().class("placeholder").child(
                if selected_label.is_empty() {
                    "Ask a question…".to_string()
                } else {
                    format!("Ask @{selected_label}…")
                },
            ));
        } else {
            input = input.child(self.chat_input.clone());
        }
        if focused {
            input = input.child(span().class("caret").child(""));
        }
        let row_class = if focused {
            "chat-input-row focus"
        } else {
            "chat-input-row"
        };
        let mut input_row = div()
            .id("chat-input-row")
            .class(row_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.focus = FocusArea::Chat;
                    cx.notify();
                }),
            );
        if !selected_label.is_empty() {
            input_row = input_row
                .child(div().class("chat-input-target").child(format!("@{selected_label}")));
        }
        input_row = input_row.child(input);
        if active_request.is_some() {
            input_row = input_row.child(
                div()
                    .id("chat-stop")
                    .class("chat-send chat-stop")
                    .title("Stop")
                    .child(icons::icon(icons::DEBUG_STOP))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.cancel_active_chat(cx);
                    })),
            );
        }
        input_row = input_row.child(
            div()
                .id("chat-send")
                .class("chat-send")
                .title("Send")
                .child(icons::icon(icons::SEND))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.submit_chat_input(cx);
                })),
        );
        body = body.child(input_row);
        let _ = active_request;
        self.chat_messages = messages;
        body
    }

    /// Resolve an extension-provided chat reference and only allow opening
    /// regular files whose canonical path stays inside the workspace root.
    fn chat_reference_path_in_workspace(&self, path: &std::path::Path) -> Option<std::path::PathBuf> {
        let root = self.workspace.root.as_deref()?;
        let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let path_canon = path.canonicalize().ok()?;
        (path_canon == root_canon || path_canon.starts_with(&root_canon)).then_some(path_canon)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bucode-chat-unit-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn chat_bounds_untrusted_parts_followups_and_input() {
        let huge = "x".repeat(MAX_CHAT_PART_TEXT_BYTES * 2);
        let huge_field = "f".repeat(MAX_CHAT_FIELD_BYTES * 2);
        let huge_arg = "a".repeat(MAX_CHAT_ARGS_BYTES * 2);
        let part = ChatPart::from(ExtChatPart {
            kind: huge_field.clone(),
            text: huge.clone(),
            uri: Some(huge_field.clone()),
            language: Some(huge_field.clone()),
            command: Some(huge_field.clone()),
            args: vec![serde_json::json!(huge_arg), serde_json::json!(1)],
        });
        assert!(part.kind.len() <= MAX_CHAT_FIELD_BYTES);
        assert!(part.text.len() <= MAX_CHAT_PART_TEXT_BYTES);
        assert!(part.uri.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);
        assert!(part.language.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);
        assert!(part.command.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);
        assert!(part.args.is_empty());

        let followup = ChatFollowup::from(ExtChatFollowup {
            prompt: huge.clone(),
            title: huge_field.clone(),
            participant: Some(huge_field.clone()),
            command: Some(huge_field.clone()),
        });
        assert!(followup.prompt.len() <= MAX_CHAT_PART_TEXT_BYTES);
        assert!(followup.title.len() <= MAX_CHAT_FIELD_BYTES);
        assert!(followup.participant.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);
        assert!(followup.command.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);

        let user = ChatMessage::user(&huge, Some(huge_field.clone()));
        assert!(user.parts[0].text.len() <= MAX_CHAT_PART_TEXT_BYTES);
        assert!(user.command.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);
        let assistant = ChatMessage::assistant(huge_field.clone(), None, 1);
        assert!(assistant.participant.as_ref().unwrap().len() <= MAX_CHAT_FIELD_BYTES);

        let mut input = String::new();
        push_bounded_chat_input(&mut input, &huge);
        assert_eq!(input.len(), MAX_CHAT_INPUT_BYTES);
        // A multi-byte boundary is never split.
        let mut input = "a".repeat(MAX_CHAT_INPUT_BYTES - 1);
        push_bounded_chat_input(&mut input, "é");
        assert_eq!(input.len(), MAX_CHAT_INPUT_BYTES - 1);
        assert!("a".repeat(MAX_CHAT_INPUT_BYTES - 1) == input);
    }

    #[test]
    fn busy_submit_preserves_draft_and_transcript() {
        let cfg = temp_config("busy");
        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(None, Some(cfg.clone())))
                })
                .unwrap();
            h.root()
                .update(cx, |wb, cx| {
                    wb.chat_active_request = Some(41);
                    wb.chat_input = "keep this draft".to_string();
                    wb.submit_chat_input(cx);
                    assert_eq!(wb.chat_input, "keep this draft");
                    assert!(wb.chat_messages.is_empty());
                    assert_eq!(wb.chat_active_request, Some(41));
                    assert_eq!(
                        wb.status_message.as_deref(),
                        Some("A chat request is already in progress")
                    );
                });
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }
}
