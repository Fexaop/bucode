//! Status bar: git branch on the left; cursor, indentation, encoding,
//! language on the right.

use blenderui::prelude::*;

use super::{FocusArea, Workbench};

impl Workbench {
    pub(crate) fn render_statusbar(&mut self, cx: &mut Context<Self>) -> Div {
        let mut left = div().class("status-left");
        left = left.child(
            div()
                .id("status-remote")
                .class("status-item status-remote")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.status_message = Some("Remote: not connected".to_string());
                    cx.notify();
                }))
                .child("><"),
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
                    .child(format!("▶ {text}")),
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
                .child(format!("⊗ {errors}  ⚠ {warnings}")),
        );
        let branch = self
            .git_status
            .branch
            .clone()
            .or_else(|| self.workspace.git_branch.clone());
        if branch.is_some() || self.git_status.is_repo {
            let label = if let Some(branch) = branch {
                let count = self.git_status.change_count();
                if count > 0 {
                    format!("{branch} {count}")
                } else {
                    branch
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
                    .child(img().src("assets/icons/git.svg"))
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
                    .child("↻"),
            );
        }
        let progresses: Vec<(i64, super::ExtProgressState)> = self
            .ext_progress
            .iter()
            .map(|(id, progress)| (*id, progress.clone()))
            .collect();
        for (id, progress) in progresses {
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
        if let Some(msg) = self.status_message.clone() {
            left = left.child(div().class("status-item").child(msg));
        }

        let mut right = div().class("status-right");
        let ext_items: Vec<(String, crate::workbench::ExtStatusItem)> = self
            .ext_status_items
            .iter()
            .filter(|(_, item)| item.visible && !item.text.is_empty())
            .map(|(id, item)| (id.clone(), item.clone()))
            .collect();
        for (id, item) in ext_items {
            let command = item.command.clone();
            let mut el = div()
                .id(format!("status-ext-{id}"))
                .class("status-item")
                .child(item.text.clone());
            if let Some(cmd) = command {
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

        div().class("statusbar").child(left).child(right)
    }
}

/// Infer the active document's indentation style from its contents. The
/// editor inserts `INDENT` spaces for new indentation; files dominated by
/// tab-indented lines are labelled accordingly.
fn indent_label(doc: &crate::model::document::TextDocument) -> String {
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
        "Tabs".to_string()
    } else {
        format!("Spaces: {}", crate::model::document::INDENT.len())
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
}
