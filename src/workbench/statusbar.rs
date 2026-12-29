//! Status bar: git branch on the left; cursor, indentation, encoding,
//! language on the right.

use std::borrow::Cow;

use blenderui::prelude::*;

use super::icons;
use super::{FocusArea, Workbench};

impl Workbench {
    pub(crate) fn render_statusbar(&mut self, cx: &mut Context<Self>) -> Div {
        let mut left = div().class("status-left");
        left = left.child(
            div()
                .id("status-remote")
                .class("status-item status-remote")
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
                    .class("status-item status-debug")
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
                .class("status-item")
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
                    .class("status-item")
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
                    .class("status-item")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_git(cx);
                        cx.notify();
                    }))
                    .child(icons::icon(icons::SYNC)),
            );
        }
        for (&id, progress) in &self.ext_progress {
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
            let mut el = div()
                .id(format!("status-progress-{id}"))
                .class("status-item")
                .child(text);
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
            left = left.child(div().class("status-item").child(msg.to_string()));
        }

        let mut right = div().class("status-right");
        for (id, item) in self
            .ext_status_items
            .iter()
            .filter(|(_, item)| item.visible && !item.text.is_empty())
        {
            let mut el = div()
                .id(format!("status-ext-{id}"))
                .class("status-item")
                .child(item.text.clone());
            if let Some(cmd) = item.command.as_deref() {
                let cmd = cmd.to_string();
                el = el.on_click(cx.listener(move |this, _, _, cx| {
                    this.run_extension_command(&cmd, cx);
                    cx.notify();
                }));
            }
            right = right.child(el);
        }
        if let Some(open) = self.active_doc() {
            let cursor = open.doc.cursor();
            right = right.child(
                div()
                    .id("status-cursor")
                    .class("status-item")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.focus = FocusArea::Editor;
                        cx.notify();
                    }))
                    .child(format!("Ln {}, Col {}", cursor.line + 1, cursor.col + 1)),
            );
            right = right.child(div().class("status-item").child(indent_label(&open.doc)));
            right = right.child(div().class("status-item").child("UTF-8"));
            right = right.child(div().class("status-item").child("LF"));
            right = right.child(
                div()
                    .id("status-language")
                    .class("status-item")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_palette(super::PaletteMode::Command);
                        cx.notify();
                    }))
                    .child(open.doc.language.name()),
            );
        }

        div().id("statusbar").class("statusbar").child(left).child(right)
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
}
