//! Status bar: git branch on the left; cursor, indentation, encoding,
//! language on the right.

use std::borrow::Cow;
use std::collections::BTreeMap;

use blenderui::prelude::*;

use super::icons;
use super::{ExtStatusItem, Workbench};

const STATUS_MESSAGE_MAX_CHARS: usize = 120;
const STATUS_TOOLTIP_MAX_CHARS: usize = 1024;
/// Maximum characters rendered from one status item label.
const STATUS_ITEM_TEXT_MAX_CHARS: usize = 512;
/// Extension status items are kept intact a little longer so state-tracker
/// items expose their full state, while rendering stays capped above.
const STATUS_ITEM_STORED_TEXT_MAX_CHARS: usize = 1024;
const STATUS_ITEM_ICON_LIMIT: usize = 32;
const COMMAND_ERROR_SUMMARY_MAX_CHARS: usize = 180;
const COMMAND_ERROR_LOG_MAX_LINES: usize = 16;
const COMMAND_ERROR_LOG_LINE_MAX_CHARS: usize = 400;

/// A parsed `StatusBarItem.text` segment. Codicon markup (`$(name)`,
/// `$(name~spin)`) becomes `Icon`; literal text is cleaned to a single line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum StatusTextPart {
    Text(String),
    Icon { glyph: &'static str, spin: bool },
}

/// Collapse whitespace and control characters into single spaces for compact
/// one-line status bar rendering.
fn clean_inline(raw: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

/// Truncate to at most `max_chars` Unicode scalar values, appending `…` when
/// shortened. Returns the bounded string and whether truncation happened.
fn truncate_chars(raw: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (String::new(), !raw.is_empty());
    }
    if raw.chars().count() <= max_chars {
        return (raw.to_string(), false);
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = raw.chars().take(keep).collect();
    out.push('…');
    (out, true)
}

/// Bound a single-line status message/progress label. Callers put the full
/// text in a tooltip so clipping/ellipsis never hides information outright.
pub(super) fn bound_status_message(raw: &str, max_chars: usize) -> (String, bool) {
    let clean = clean_inline(raw);
    truncate_chars(&clean, max_chars)
}

/// Bound untrusted extension status-bar text before storing it.
pub(super) fn bound_status_item_text(raw: &str) -> String {
    let trimmed = raw.trim();
    let (bounded, _) = truncate_chars(trimmed, STATUS_ITEM_STORED_TEXT_MAX_CHARS);
    bounded
}

/// Bound a tooltip/title attribute from extension input.
pub(super) fn bound_tooltip_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('\0');
    if trimmed.is_empty() {
        return None;
    }
    let clean = trimmed.replace('\0', "");
    let (bounded, _) = truncate_chars(&clean, STATUS_TOOLTIP_MAX_CHARS);
    Some(bounded)
}

/// Parse VS Code status-bar text with codicon markup. Unknown icons are
/// dropped instead of leaking literal `$(name)` into the status bar.
pub(super) fn parse_status_text(raw: &str) -> Vec<StatusTextPart> {
    let mut parts = Vec::new();
    let mut used_text_chars = 0usize;
    let mut icon_count = 0usize;
    let mut pos = 0usize;
    let mut pending = String::new();

    while pos < raw.len() {
        let Some(rel) = raw[pos..].find("$(") else {
            break;
        };
        let marker_start = pos + rel;
        append_raw_capped(&mut pending, &raw[pos..marker_start]);
        let body_start = marker_start + 2;
        let Some(close_rel) = raw[body_start..].find(')') else {
            // Unterminated marker: keep it as ordinary text rather than
            // swallowing the rest of the label.
            append_raw_capped(&mut pending, &raw[marker_start..]);
            pos = raw.len();
            break;
        };
        let close = body_start + close_rel;
        let body = &raw[body_start..close];
        let parsed = (icon_count < STATUS_ITEM_ICON_LIMIT)
            .then(|| parse_icon_spec(body))
            .flatten()
            .and_then(|(name, spin)| {
                icons::glyph_for_name(name).map(|glyph| (glyph, spin))
            });
        if let Some((glyph, spin)) = parsed {
            flush_pending_text(&mut parts, &mut pending, &mut used_text_chars);
            parts.push(StatusTextPart::Icon { glyph, spin });
            icon_count += 1;
        }
        // Unknown icons are dropped without splitting the surrounding text.
        pos = close + 1;
    }
    append_raw_capped(&mut pending, &raw[pos..]);
    flush_pending_text(&mut parts, &mut pending, &mut used_text_chars);
    parts
}

fn append_raw_capped(pending: &mut String, chunk: &str) {
    const PENDING_RAW_MAX_BYTES: usize = 4096;
    if pending.len() >= PENDING_RAW_MAX_BYTES || chunk.is_empty() {
        return;
    }
    let room = PENDING_RAW_MAX_BYTES - pending.len();
    if chunk.len() <= room {
        pending.push_str(chunk);
        return;
    }
    let mut end = room;
    while end > 0 && !chunk.is_char_boundary(end) {
        end -= 1;
    }
    pending.push_str(&chunk[..end]);
}

fn flush_pending_text(
    parts: &mut Vec<StatusTextPart>,
    pending: &mut String,
    used_text_chars: &mut usize,
) {
    if pending.is_empty() {
        return;
    }
    push_text_part(parts, pending, used_text_chars);
    pending.clear();
}

fn parse_icon_spec(body: &str) -> Option<(&str, bool)> {
    let mut segments = body.split('~');
    let name = segments.next()?.trim();
    if name.is_empty() || name.len() > 64 {
        return None;
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let spin = segments.any(|modifier| modifier.trim().eq_ignore_ascii_case("spin"));
    Some((name, spin))
}

fn push_text_part(parts: &mut Vec<StatusTextPart>, chunk: &str, used: &mut usize) {
    if *used >= STATUS_ITEM_TEXT_MAX_CHARS {
        return;
    }
    let clean = clean_inline(chunk);
    if clean.is_empty() {
        return;
    }
    let remaining = STATUS_ITEM_TEXT_MAX_CHARS - *used;
    let (bounded, _) = truncate_chars(&clean, remaining);
    *used += bounded.chars().count();
    parts.push(StatusTextPart::Text(bounded));
}

/// Split visible extension status items into left/right groups and order each
/// group the way VS Code does: higher priority first, i.e. further left
/// within its alignment slot, with the id as a deterministic tie-breaker.
pub(super) fn partition_extension_status_items(
    items: &BTreeMap<String, ExtStatusItem>,
) -> (
    Vec<(&str, &ExtStatusItem)>,
    Vec<(&str, &ExtStatusItem)>,
) {
    let mut left = Vec::new();
    let mut right = Vec::new();
    for (id, item) in items {
        if !item.visible || parse_status_text(&item.text).is_empty() {
            continue;
        }
        if item.alignment == 2 {
            right.push((id.as_str(), item));
        } else {
            left.push((id.as_str(), item));
        }
    }
    let order = |a: &(&str, &ExtStatusItem), b: &(&str, &ExtStatusItem)| {
        b.1.priority
            .cmp(&a.1.priority)
            .then_with(|| a.0.cmp(b.0))
    };
    left.sort_by(order);
    right.sort_by(order);
    (left, right)
}

pub(super) fn status_item_tooltip(item: &ExtStatusItem) -> Option<String> {
    let raw = item
        .tooltip
        .as_deref()
        .map(str::trim)
        .filter(|tip| !tip.is_empty())
        .or_else(|| {
            let name = item.name.trim();
            (!name.is_empty()).then_some(name)
        })?;
    bound_tooltip_text(raw)
}

fn safe_hex_color(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix('#')?;
    (matches!(hex.len(), 3 | 4 | 6 | 8)
        && hex.bytes().all(|b| b.is_ascii_hexdigit()))
    .then_some(trimmed)
}

fn matches_theme_id(raw: &str, ids: &[&str]) -> bool {
    ids.iter().any(|id| raw.trim().eq_ignore_ascii_case(id))
}

fn foreground_class(raw: &str) -> Option<&'static str> {
    if matches_theme_id(
        raw,
        &[
            "statusBarItem.errorForeground",
            "errorForeground",
            "editorError.foreground",
        ],
    ) {
        Some("status-color-error")
    } else if matches_theme_id(
        raw,
        &[
            "statusBarItem.warningForeground",
            "warningForeground",
            "editorWarning.foreground",
        ],
    ) {
        Some("status-color-warning")
    } else if matches_theme_id(
        raw,
        &[
            "statusBarItem.prominentForeground",
            "prominentForeground",
            "statusBarItem.remoteForeground",
            "remoteForeground",
        ],
    ) {
        Some("status-color-prominent")
    } else {
        None
    }
}

fn background_class(raw: &str) -> Option<&'static str> {
    if matches_theme_id(raw, &["statusBarItem.errorBackground", "errorBackground"]) {
        Some("status-bg-error")
    } else if matches_theme_id(
        raw,
        &["statusBarItem.warningBackground", "warningBackground"],
    ) {
        Some("status-bg-warning")
    } else if matches_theme_id(
        raw,
        &[
            "statusBarItem.prominentBackground",
            "prominentBackground",
            "statusBarItem.remoteBackground",
            "remoteBackground",
        ],
    ) {
        Some("status-bg-prominent")
    } else {
        None
    }
}

/// Map extension-supplied colors to a small allowlist of theme classes and
/// strictly validated hex inline style. Arbitrary CSS is never accepted.
pub(super) fn status_item_colors(item: &ExtStatusItem) -> (String, String) {
    let mut classes = String::new();
    let mut style = String::new();
    let mut push_class = |class: &str| {
        if !classes.is_empty() {
            classes.push(' ');
        }
        classes.push_str(class);
    };
    if item.color.is_none() {
        match item.severity {
            1 => push_class("status-color-warning"),
            2 => push_class("status-color-error"),
            _ => {}
        }
    }
    if let Some(fg) = item.color.as_deref() {
        if let Some(hex) = safe_hex_color(fg) {
            style.push_str("color: ");
            style.push_str(hex);
            style.push(';');
        } else if let Some(class) = foreground_class(fg) {
            push_class(class);
        }
    }
    if let Some(bg) = item.background_color.as_deref() {
        if let Some(hex) = safe_hex_color(bg) {
            style.push_str("background-color: ");
            style.push_str(hex);
            style.push(';');
        } else if let Some(class) = background_class(bg) {
            push_class(class);
        }
    }
    (classes, style)
}

/// Concise, single-line toast text for a failed extension command. The full
/// error (including JS stacks) goes to the Output panel, never the status bar.
pub(super) fn command_error_summary(raw: &str) -> String {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("unknown error");
    let full = format!("Extension command failed: {line}");
    let (bounded, _) = bound_status_message(&full, COMMAND_ERROR_SUMMARY_MAX_CHARS);
    if bounded.is_empty() {
        "Extension command failed".to_string()
    } else {
        bounded
    }
}

/// Bounded Output-panel lines for a failed extension command so huge JS error
/// stacks cannot flood the output buffer or UI.
pub(super) fn command_error_log_lines(raw: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let total_lines = raw.lines().count().max(1);
    let mut emitted = 0usize;
    for line in raw.lines() {
        if emitted >= COMMAND_ERROR_LOG_MAX_LINES {
            break;
        }
        if lines.is_empty() && line.trim().is_empty() {
            continue;
        }
        let expanded = line.replace('\t', "    ");
        let (bounded, _) = truncate_chars(&expanded, COMMAND_ERROR_LOG_LINE_MAX_CHARS);
        if lines.is_empty() {
            lines.push(format!("[extension] command failed: {bounded}"));
        } else {
            lines.push(format!("  {bounded}"));
        }
        emitted += 1;
    }
    if emitted < total_lines && emitted > 0 {
        lines.push(format!(
            "  … ({} more lines)",
            total_lines.saturating_sub(emitted)
        ));
    }
    if lines.is_empty() {
        lines.push("[extension] command failed: unknown error".to_string());
    }
    lines
}

impl Workbench {
    pub(crate) fn render_statusbar(&mut self, cx: &mut Context<Self>) -> Div {
        let mut left = div().class("status-left");
        left = left.child(
            div()
                .id("status-remote")
                .class("status-item status-core status-remote")
                .on_click(cx.listener(|this, e: &ClickEvent, window, cx| {
                    let (x, y) = window
                        .bounds_of("status-remote")
                        .map(|b| (b.origin.x, b.origin.y + b.size.height))
                        .unwrap_or((e.down.position.x.0, e.down.position.y.0));
                    if !this.open_remote_indicator_menu(x, y, cx) {
                        this.status_message = Some("Remote: not connected".to_string());
                        cx.notify();
                    }
                }))
                .child(icons::icon(icons::REMOTE)),
        );
        if self.debug.is_active() {
            let text = match self.debug.status {
                super::DebugStatus::Starting => "Starting debug session".to_string(),
                super::DebugStatus::Running => format!(
                    "Running {}",
                    self.debug.session_name.as_deref().unwrap_or("debug session")
                ),
                super::DebugStatus::Paused => match self.debug.stop_reason.as_deref() {
                    Some("step") => "Paused on step".to_string(),
                    Some("exception") => "Paused on exception".to_string(),
                    Some("pause") => "Paused".to_string(),
                    Some("entry") => "Paused on entry".to_string(),
                    _ => "Paused on breakpoint".to_string(),
                },
                _ => "Debug".to_string(),
            };
            left = left.child(
                div()
                    .id("status-debug")
                    .class("status-item status-core status-debug")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.debug_open_console(cx);
                    }))
                    .child(icons::icon(icons::DEBUG_START))
                    .child(text),
            );
        }
        let (errors, warnings) = self.workspace_diagnostic_counts();
        left = left.child(
            div()
                .id("status-diagnostics")
                .class("status-item status-core")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.panel_visible = true;
                    this.panel_tab = super::PanelTab::Problems;
                    cx.notify();
                }))
                .child(icons::icon(icons::ERROR))
                .child(errors.to_string())
                .child(icons::icon(icons::WARNING))
                .child(warnings.to_string()),
        );
        let branch = self
            .git_status
            .branch
            .as_deref()
            .or(self.workspace.git_branch.as_deref());
        if branch.is_some() || self.git_status.is_repo {
            let label = if let Some(branch) = branch {
                let count = self.git_status.change_count();
                if count > 0 {
                    format!("{branch} {count}")
                } else {
                    branch.to_string()
                }
            } else {
                "0".to_string()
            };
            left = left.child(
                div()
                    .id("status-git")
                    .class("status-item status-core")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_scm_panel(cx);
                    }))
                    .child(icons::icon(icons::SOURCE_CONTROL))
                    .child(label),
            );
        }
        if self.git_status.is_repo {
            left = left.child(
                div()
                    .id("status-sync")
                    .class("status-item status-core")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_git(cx);
                        cx.notify();
                    }))
                    .child(icons::icon(icons::SYNC)),
            );
        }
        for (&id, progress) in &self.ext_progress {
            if progress.location == "notification" {
                continue;
            }
            let mut text = progress.title.clone();
            if !progress.message.is_empty() {
                if !text.is_empty() {
                    text.push_str(" — ");
                }
                text.push_str(&progress.message);
            }
            if let Some(value) = progress.value {
                text.push_str(&format!(" {}%", (value * 100.0).round() as i32));
            }
            if text.is_empty() {
                text = "Working…".to_string();
            }
            let (display, _) = bound_status_message(&text, STATUS_MESSAGE_MAX_CHARS);
            let title = bound_tooltip_text(&text).unwrap_or_default();
            let mut el = div()
                .id(format!("status-progress-{id}"))
                .class("status-item status-progress")
                .title(title)
                .child(span().class("status-text").child(display));
            if progress.cancellable {
                el = el.on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(host) = &this.exthost {
                        host.cancel_progress(id);
                    }
                    cx.notify();
                }));
            }
            left = left.child(el);
        }
        if let Some(msg) = self.status_message.as_deref() {
            let trimmed = msg.trim();
            if !trimmed.is_empty() {
                let (display, _) = bound_status_message(trimmed, STATUS_MESSAGE_MAX_CHARS);
                if !display.is_empty() {
                    let title = bound_tooltip_text(trimmed).unwrap_or_default();
                    left = left.child(
                        div()
                            .id("status-message")
                            .class("status-item status-message")
                            .title(title)
                            .child(span().class("status-text").child(display)),
                    );
                }
            }
        }

        let (left_ext, right_ext) = partition_extension_status_items(&self.ext_status_items);
        for (id, item) in left_ext {
            if let Some(el) = self.render_ext_status_item(id, item, cx) {
                left = left.child(el);
            }
        }

        let mut right = div().class("status-right");
        for (id, item) in right_ext {
            if let Some(el) = self.render_ext_status_item(id, item, cx) {
                right = right.child(el);
            }
        }
        let unread = self.notification_center.unread;
        let mut bell = div()
            .id("status-notifications")
            .class("status-item status-core status-notifications")
            .title("Notifications")
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_notification_center();
                cx.notify();
            }))
            .child(icons::icon(if unread > 0 {
                icons::BELL_DOT
            } else {
                icons::BELL
            }));
        if unread > 0 {
            bell = bell.child(span().class("status-notification-badge").child(unread.to_string()));
        }
        right = right.child(bell);
        if let Some(open) = self.active_doc() {
            let cursor = open.doc.cursor();
            right = right.child(
                div()
                    .id("status-cursor")
                    .class("status-item status-core")
                    .title("Go to Line/Column")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_input(
                            super::InputPurpose::GoToLine,
                            "Go to Line/Column",
                            "",
                        );
                        cx.notify();
                    }))
                    .child(format!("Ln {}, Col {}", cursor.line + 1, cursor.col + 1)),
            );
            let indent = indent_label(&open.doc);
            right = right.child(
                div()
                    .id("status-indent")
                    .class("status-item status-core")
                    .title(format!("Indentation: {indent}"))
                    .child(indent),
            );
            right = right.child(
                div()
                    .id("status-encoding")
                    .class("status-item status-core")
                    .title(format!("Select Encoding: {}", open.doc.encoding.label()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_palette(super::PaletteMode::Encoding);
                        cx.notify();
                    }))
                    .child(open.doc.encoding.label()),
            );
            right = right.child(
                div()
                    .id("status-eol")
                    .class("status-item status-core")
                    .title(format!(
                        "Select End of Line Sequence: {}",
                        open.doc.eol.label()
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_palette(super::PaletteMode::Eol);
                        cx.notify();
                    }))
                    .child(open.doc.eol.label()),
            );
            right = right.child(
                div()
                    .id("status-language")
                    .class("status-item status-core")
                    .title("Select Language Mode")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_palette(super::PaletteMode::Language);
                        cx.notify();
                    }))
                    .child(open.doc.language.name()),
            );
        }

        div().id("statusbar").class("statusbar").child(left).child(right)
    }

    fn render_ext_status_item(
        &self,
        id: &str,
        item: &ExtStatusItem,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let parts = parse_status_text(&item.text);
        if parts.is_empty() {
            return None;
        }
        let (color_classes, style) = status_item_colors(item);
        let mut el = div()
            .id(format!("status-ext-{id}"))
            .class("status-item status-ext-item");
        if !color_classes.is_empty() {
            el = el.class(color_classes);
        }
        if !style.is_empty() {
            el = el.attr("style", style);
        }
        if let Some(tip) = status_item_tooltip(item) {
            el = el.title(tip);
        }
        let mut label = div().class("status-label");
        if item.busy {
            label = label.child(icons::icon_class(icons::SYNC, "codicon-modifier-spin"));
        }
        for part in parts {
            match part {
                StatusTextPart::Text(text) => {
                    label = label.child(span().class("status-text").child(text));
                }
                StatusTextPart::Icon { glyph, spin } => {
                    let icon = icons::icon(glyph);
                    let icon = if spin {
                        icon.class("codicon-modifier-spin")
                    } else {
                        icon
                    };
                    label = label.child(icon);
                }
            }
        }
        el = el.child(label);
        if let Some(cmd) = item
            .command
            .as_deref()
            .map(str::trim)
            .filter(|cmd| !cmd.is_empty())
        {
            let cmd = cmd.to_string();
            el = el.on_click(cx.listener(move |this, _, _, cx| {
                this.run_extension_command(&cmd, cx);
                cx.notify();
            }));
        }
        Some(el)
    }
}

/// Infer the active document's indentation style from its contents. The
/// editor inserts `INDENT` spaces for new indentation; files dominated by
/// tab-indented lines are labelled accordingly.
fn indent_label(doc: &crate::model::document::TextDocument) -> Cow<'static, str> {
    let mut tab_lines = 0usize;
    let mut space_lines = 0usize;
    let limit = doc.line_count().min(2000);
    for i in 0..limit {
        let line = doc.line(i);
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let leading_len = line.len().saturating_sub(trimmed.len());
        if leading_len == 0 {
            continue;
        }
        let prefix = &line.as_bytes()[..leading_len];
        if prefix.contains(&b'\t') {
            tab_lines += 1;
        } else if prefix.contains(&b' ') {
            space_lines += 1;
        }
    }
    if tab_lines > space_lines {
        Cow::Borrowed("Tabs")
    } else {
        let indent = crate::model::document::INDENT.len();
        if indent == 4 {
            Cow::Borrowed("Spaces: 4")
        } else {
            Cow::Owned(format!("Spaces: {indent}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_item(
        text: &str,
        alignment: i32,
        priority: i32,
        visible: bool,
    ) -> ExtStatusItem {
        ExtStatusItem {
            text: text.to_string(),
            visible,
            alignment,
            priority,
            ..Default::default()
        }
    }

    #[test]
    fn indent_label_reflects_document_content() {
        let spaces = crate::model::document::TextDocument::from_text(
            None,
            "fn a() {\n    let x = 1;\n}\n",
        );
        assert_eq!(indent_label(&spaces), "Spaces: 4");
        let tabs =
            crate::model::document::TextDocument::from_text(None, "fn a() {\n\tlet x = 1;\n}\n");
        assert_eq!(indent_label(&tabs), "Tabs");
        let empty = crate::model::document::TextDocument::from_text(None, "");
        assert_eq!(indent_label(&empty), "Spaces: 4");
    }

    #[test]
    fn indent_label_counts_labeled_lines_and_ignores_blank_whitespace() {
        let mixed = crate::model::document::TextDocument::from_text(
            None,
            "a\n\tone\n  two\n    three\n\t  four\n   \n\u{00a0}nbsp\n",
        );
        // 2 tab-indented vs 3 space-indented lines; whitespace-only lines and
        // non-ASCII leading whitespace do not vote.
        assert_eq!(indent_label(&mixed), "Spaces: 4");
        let more_tabs = crate::model::document::TextDocument::from_text(
            None,
            "a\n\tone\n  two\n\t\tthree\n",
        );
        assert_eq!(indent_label(&more_tabs), "Tabs");
    }

    #[test]
    fn status_text_parses_codicons_and_strips_unknown_markup() {
        let parts = parse_status_text("$(sync~spin) Syncing $(check) done $(not-a-real-icon)!");
        assert_eq!(
            parts,
            vec![
                StatusTextPart::Icon {
                    glyph: icons::glyph_for_name("sync").unwrap(),
                    spin: true,
                },
                StatusTextPart::Text("Syncing".to_string()),
                StatusTextPart::Icon {
                    glyph: icons::glyph_for_name("check").unwrap(),
                    spin: false,
                },
                StatusTextPart::Text("done !".to_string()),
            ]
        );
        let rendered = parse_status_text("$(not-a-real-icon)");
        assert!(rendered.is_empty(), "unknown icons must not leak as text");
        let plain = parse_status_text("  Prettier   ready  ");
        assert_eq!(plain, vec![StatusTextPart::Text("Prettier ready".into())]);
    }

    #[test]
    fn extension_status_items_split_and_sort_like_vscode() {
        let mut items = BTreeMap::new();
        items.insert("left-low".to_string(), status_item("Low", 1, 0, true));
        items.insert("left-high".to_string(), status_item("High", 1, 10, true));
        items.insert("left-mid-b".to_string(), status_item("MidB", 1, 5, true));
        items.insert("left-mid-a".to_string(), status_item("MidA", 1, 5, true));
        items.insert("right-low".to_string(), status_item("RLow", 2, 0, true));
        items.insert("right-high".to_string(), status_item("RHigh", 2, 20, true));
        items.insert("hidden".to_string(), status_item("Hidden", 1, 99, false));
        items.insert("empty".to_string(), status_item("   ", 1, 99, true));
        items.insert(
            "unknown-icon".to_string(),
            status_item("$(not-a-real-icon)", 2, 99, true),
        );
        let (left, right) = partition_extension_status_items(&items);
        let left_ids: Vec<&str> = left.iter().map(|(id, _)| *id).collect();
        let right_ids: Vec<&str> = right.iter().map(|(id, _)| *id).collect();
        assert_eq!(left_ids, vec!["left-high", "left-mid-a", "left-mid-b", "left-low"]);
        assert_eq!(right_ids, vec!["right-high", "right-low"]);
    }

    #[test]
    fn long_status_messages_and_tooltips_are_bounded() {
        let huge = "x".repeat(2000);
        let (bounded, truncated) = bound_status_message(&huge, STATUS_MESSAGE_MAX_CHARS);
        assert!(truncated);
        assert_eq!(bounded.chars().count(), STATUS_MESSAGE_MAX_CHARS);
        assert!(bounded.ends_with('…'));
        let (short, truncated) = bound_status_message("Saved file", STATUS_MESSAGE_MAX_CHARS);
        assert!(!truncated);
        assert_eq!(short, "Saved file");

        let (tip, _) = truncate_chars(&huge, STATUS_TOOLTIP_MAX_CHARS);
        assert_eq!(tip.chars().count(), STATUS_TOOLTIP_MAX_CHARS);
        assert!(bound_tooltip_text("   ").is_none());

        let item = ExtStatusItem {
            text: "Ext".into(),
            visible: true,
            tooltip: Some(huge.clone()),
            ..Default::default()
        };
        let tip = status_item_tooltip(&item).unwrap();
        assert_eq!(tip.chars().count(), STATUS_TOOLTIP_MAX_CHARS);
        assert!(tip.ends_with('…'));

        // Stored extension text allows longer state dumps, but rendering still
        // caps the visible label independently.
        let stored = bound_status_item_text(&huge);
        assert_eq!(stored.chars().count(), STATUS_ITEM_STORED_TEXT_MAX_CHARS);
        assert!(stored.ends_with('…'));
        let rendered: usize = parse_status_text(&huge)
            .iter()
            .map(|part| match part {
                StatusTextPart::Text(text) => text.chars().count(),
                StatusTextPart::Icon { .. } => 0,
            })
            .sum();
        assert_eq!(rendered, STATUS_ITEM_TEXT_MAX_CHARS);
    }

    #[test]
    fn command_error_surfaces_are_bounded_and_single_line() {
        let raw = format!(
            "TypeError: Fn.languages.getDiagnostics is not a function\n{}",
            "    at handlers (extension.js:1:1)\n".repeat(50)
        );
        let summary = command_error_summary(&raw);
        assert!(!summary.contains('\n'));
        assert!(summary.chars().count() <= COMMAND_ERROR_SUMMARY_MAX_CHARS);
        assert!(summary.starts_with("Extension command failed: TypeError:"));
        assert!(summary.ends_with('…') || summary.len() < COMMAND_ERROR_SUMMARY_MAX_CHARS);

        let long_line = "z".repeat(5000);
        let lines = command_error_log_lines(&long_line);
        assert!(lines.len() <= COMMAND_ERROR_LOG_MAX_LINES + 1);
        assert!(lines[0].chars().count() <= COMMAND_ERROR_LOG_LINE_MAX_CHARS + 32);
        assert!(lines[0].starts_with("[extension] command failed:"));

        let many = command_error_log_lines(&raw);
        assert!(many.len() <= COMMAND_ERROR_LOG_MAX_LINES + 1);
        assert!(many.last().unwrap().contains("more lines"));
    }

    #[test]
    fn status_item_colors_accept_only_safe_values() {
        let mut item = ExtStatusItem {
            text: "Ext".into(),
            visible: true,
            color: Some("#ffcc00".into()),
            background_color: Some("statusBarItem.errorBackground".into()),
            ..Default::default()
        };
        let (classes, style) = status_item_colors(&item);
        assert!(classes.contains("status-bg-error"));
        assert!(style.contains("color: #ffcc00;"));
        assert!(!style.contains("background-color"));

        item.color = Some("red; background:url(evil)".into());
        item.background_color = Some("statusBarItem.warningBackground".into());
        let (classes, style) = status_item_colors(&item);
        assert_eq!(style, "");
        assert!(classes.contains("status-bg-warning"));
        assert!(!classes.contains("status-color"));

        let mut warning = ExtStatusItem {
            severity: 1,
            ..Default::default()
        };
        assert!(status_item_colors(&warning).0.contains("status-color-warning"));
        warning.severity = 2;
        assert!(status_item_colors(&warning).0.contains("status-color-error"));
        warning.color = Some("#abcdef".into());
        let (classes, style) = status_item_colors(&warning);
        assert!(style.contains("color: #abcdef;"));
        assert!(!classes.contains("status-color"));
    }
}
