//! Status bar: git branch on the left; cursor, indentation, encoding,
//! language on the right.

use blenderui::prelude::*;

use super::{FocusArea, Workbench};

impl Workbench {
    pub(crate) fn render_statusbar(&mut self, cx: &mut Context<Self>) -> Div {
        let mut left = div().class("status-left");
        let branch = self
            .git_status
            .branch
            .clone()
            .or_else(|| self.workspace.git_branch.clone());
        if let Some(branch) = branch {
            let count = self.git_status.change_count();
            let label = if count > 0 {
                format!("{branch} {count}")
            } else {
                branch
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
        } else {
            left = left.child(
                div()
                    .id("status-git")
                    .class("status-item")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_scm_panel(cx);
                    }))
                    .child(img().src("assets/icons/git.svg"))
                    .child("0"),
            );
        }
        if let Some(msg) = self.status_message.clone() {
            left = left.child(div().class("status-item").child(msg));
        }

        let mut right = div().class("status-right");
        if let Some(text) = self.debug_status_text() {
            right = right.child(
                div()
                    .id("status-debug")
                    .class("status-item status-debug")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.debug_open_console();
                        cx.notify();
                    }))
                    .child(text),
            );
        }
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
        let (errors, warnings) = self.workspace_diagnostic_counts();
        if errors > 0 || warnings > 0 {
            right = right.child(
                div()
                    .id("status-diagnostics")
                    .class("status-item")
                    .child(format!("⊗ {errors}  ⚠ {warnings}")),
            );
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
            right = right.child(div().class("status-item").child("Spaces: 4"));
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
        } else if self.workspace.root.is_some() {
            right = right.child(div().class("status-item").child("Spaces: 4"));
            right = right.child(div().class("status-item").child("UTF-8"));
            right = right.child(div().class("status-item").child("LF"));
        }

        div().class("statusbar").child(left).child(right)
    }
}
