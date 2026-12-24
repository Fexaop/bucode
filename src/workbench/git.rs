//! Sources Control panel: git status refresh (background), stage/unstage/
//! discard/commit actions, commit-message input and the sidebar list.

use std::path::Path;
use std::thread;

use blenderui::prelude::*;

use crate::model::git::{self, GitChange};

use super::{ConfirmAction, ConfirmState, FocusArea, Overlay, SidebarView, Workbench};

pub(super) enum GitAction {
    Stage(String),
    Unstage(String),
    Discard { rel_path: String, untracked: bool },
    Commit(String),
    StageAll,
}

struct ActionResult {
    message: String,
    clear_message: bool,
}

impl GitAction {
    fn run(self, root: &Path) -> Result<ActionResult, String> {
        match self {
            GitAction::Stage(path) => git::stage(root, &path).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::Unstage(path) => git::unstage(root, &path).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::Discard {
                rel_path,
                untracked,
            } => git::discard(root, &rel_path, untracked).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
            GitAction::Commit(message) => {
                git::commit(root, &message).map(|message| ActionResult {
                    message,
                    clear_message: true,
                })
            }
            GitAction::StageAll => git::stage_all(root).map(|message| ActionResult {
                message,
                clear_message: false,
            }),
        }
    }
}

impl Workbench {
    pub(super) fn ensure_git_status(&mut self, cx: &mut Context<Self>) {
        let root = self.workspace.root.clone();
        if self.git_root != root {
            self.git_root = root.clone();
            self.git_status = Default::default();
            if root.is_some() {
                self.refresh_git(cx);
            }
        }
    }

    pub(super) fn refresh_git(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.root.clone() else {
            return;
        };
        self.git_generation += 1;
        let generation = self.git_generation;
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let _ = thread::Builder::new()
            .name("bucode-git".into())
            .spawn(move || {
                let status = git::query_status(&root);
                sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        if generation == wb.git_generation {
                            if status.branch.is_some() {
                                wb.workspace.git_branch = status.branch.clone();
                            }
                            wb.git_status = status;
                        }
                        cx.notify();
                    });
                });
            });
    }

    pub(super) fn run_git_action(&mut self, action: GitAction, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.root.clone() else {
            return;
        };
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let _ = thread::Builder::new()
            .name("bucode-git-action".into())
            .spawn(move || {
                let result = action.run(&root);
                sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        match &result {
                            Ok(res) => {
                                wb.status_message = Some(res.message.clone());
                                wb.push_output(format!("git: {}", res.message));
                                if res.clear_message {
                                    wb.scm_message.clear();
                                }
                            }
                            Err(e) => {
                                wb.status_message = Some(format!("git: {e}"));
                                wb.push_output(format!("git error: {e}"));
                            }
                        }
                        wb.refresh_git(cx);
                        cx.notify();
                    });
                });
            });
    }

    pub(super) fn scm_key(
        &mut self,
        e: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers.clone();
        match key {
            "Escape" => {
                self.focus = FocusArea::Explorer;
            }
            "Return" | "KP_Enter" => {
                let msg = self.scm_message.trim().to_string();
                if !msg.is_empty() {
                    self.focus = FocusArea::Explorer;
                    self.run_git_action(GitAction::Commit(msg), cx);
                }
            }
            "BackSpace" => {
                self.scm_message.pop();
            }
            "space" if !mods.control && !mods.alt => {
                self.scm_message.push(' ');
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            self.scm_message.push_str(ch);
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    fn open_git_file(&mut self, rel_path: &str) {
        let Some(root) = self.workspace.root.clone() else {
            return;
        };
        let full = root.join(rel_path);
        if full.exists() {
            self.load_file(&full);
        } else {
            self.status_message = Some(format!("{rel_path} no longer exists"));
        }
    }

    pub(super) fn render_scm_body(&mut self, cx: &mut Context<Self>) -> Div {
        let mut body = div().id("scm-scroll").class("sidebar-body");
        if self.workspace.root.is_none() {
            return body.child(
                div()
                    .class("sidebar-empty")
                    .child("Open a folder to see its Git changes."),
            );
        }
        if !self.git_status.is_repo {
            body = body.child(
                div()
                    .class("sidebar-empty")
                    .child("The folder is not a Git repository."),
            );
            return body.child(
                div().class("scm-refresh-row").child(
                    div()
                        .id("scm-refresh")
                        .class("btn secondary")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.git_root = None;
                            this.refresh_git(cx);
                            cx.notify();
                        }))
                        .child("Refresh"),
                ),
            );
        }

        // Branch / ahead-behind header with refresh.
        let branch = self
            .git_status
            .branch
            .clone()
            .unwrap_or_else(|| "HEAD".to_string());
        let mut branch_text = branch;
        if self.git_status.ahead > 0 {
            branch_text.push_str(&format!(" ↑{}", self.git_status.ahead));
        }
        if self.git_status.behind > 0 {
            branch_text.push_str(&format!(" ↓{}", self.git_status.behind));
        }
        body = body.child(
            div()
                .class("scm-header")
                .child(img().src("assets/icons/git.svg").css("width", "14px").css("height", "14px"))
                .child(span().class("scm-branch").child(branch_text))
                .child(
                    div()
                        .id("scm-refresh")
                        .class("scm-refresh")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.refresh_git(cx);
                                cx.notify();
                            }),
                        )
                        .child("↻"),
                ),
        );

        // Commit message input.
        let focused = self.focus == FocusArea::ScmInput;
        let box_class = if focused {
            "scm-input-box focus"
        } else {
            "scm-input-box"
        };
        let mut input = span().class(if self.scm_message.is_empty() {
            "scm-input placeholder"
        } else {
            "scm-input"
        });
        if self.scm_message.is_empty() {
            input = input.child("Message (Enter to commit)");
        } else {
            input = input.child(self.scm_message.clone());
        }
        if focused {
            input = input.child(span().class("caret").child(""));
        }
        body = body.child(
            div()
                .id("scm-input-box")
                .class(box_class)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.focus = FocusArea::ScmInput;
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(input),
        );
        let can_commit = !self.scm_message.trim().is_empty();
        let commit_class = if can_commit {
            "btn scm-commit"
        } else {
            "btn scm-commit disabled"
        };
        body = body.child(
            div()
                .class("scm-commit-row")
                .child(
                    div()
                        .id("scm-commit")
                        .class(commit_class)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let msg = this.scm_message.trim().to_string();
                            if !msg.is_empty() {
                                this.focus = FocusArea::Explorer;
                                this.run_git_action(GitAction::Commit(msg), cx);
                            }
                            cx.notify();
                        }))
                        .child("✓ Commit"),
                )
                .child(
                    div()
                        .id("scm-stage-all")
                        .class("btn secondary scm-stage-all")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.run_git_action(GitAction::StageAll, cx);
                            cx.notify();
                        }))
                        .child("Stage All"),
                ),
        );

        let staged = self.git_status.staged.clone();
        let mut changes = self.git_status.unstaged.clone();
        changes.extend(self.git_status.conflicts.clone());
        if staged.is_empty() && changes.is_empty() {
            body = body.child(
                div()
                    .class("sidebar-empty")
                    .child("No changes in the working tree."),
            );
            return body;
        }
        if !staged.is_empty() {
            body = body.child(self.render_git_section("Staged Changes", &staged, true, cx));
        }
        if !changes.is_empty() {
            let mut changes = changes;
            changes.sort_by(|a, b| a.path.cmp(&b.path));
            body = body.child(self.render_git_section("Changes", &changes, false, cx));
        }
        body
    }

    fn render_git_section(
        &self,
        title: &str,
        changes: &[GitChange],
        staged: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut section = div().class("scm-section");
        section = section.child(
            div()
                .class("section-header")
                .child(format!("{} ({})", title.to_uppercase(), changes.len())),
        );
        for (i, change) in changes.iter().enumerate() {
            let path = change.path.clone();
            let status = change.status;
            let is_untracked = status == '?';
            let (name, dir) = match path.rsplit_once('/') {
                Some((d, n)) => (n.to_string(), format!("{d}/")),
                None => (path.clone(), String::new()),
            };
            let row_id = if staged {
                format!("scm-staged-{i}")
            } else {
                format!("scm-change-{i}")
            };
            let mut row = div()
                .id(row_id)
                .class("scm-row")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.open_git_file(&path);
                        cx.notify();
                    }),
                )
                .child(
                    span()
                        .class(format!("scm-status st-{}", status.to_ascii_lowercase()))
                        .child(status.to_string()),
                )
                .child(span().class("scm-name").child(name));
            if !dir.is_empty() {
                row = row.child(span().class("scm-dir").child(dir));
            }
            row = row.child(div().class("scm-row-spacer"));
            if staged {
                let p = change.path.clone();
                row = row.child(
                    div()
                        .id(format!("scm-unstage-{i}"))
                        .class("scm-btn")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.run_git_action(GitAction::Unstage(p.clone()), cx);
                                cx.notify();
                            }),
                        )
                        .child("−"),
                );
            } else {
                let p = change.path.clone();
                let p_discard = change.path.clone();
                row = row.child(
                    div()
                        .id(format!("scm-stage-{i}"))
                        .class("scm-btn")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.run_git_action(GitAction::Stage(p.clone()), cx);
                                cx.notify();
                            }),
                        )
                        .child("+"),
                );
                row = row.child(
                    div()
                        .id(format!("scm-discard-{i}"))
                        .class("scm-btn")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.overlay = Overlay::Confirm(ConfirmState {
                                    message: format!(
                                        "Discard changes in {}? This cannot be undone.",
                                        p_discard
                                    ),
                                    action: ConfirmAction::DiscardFile {
                                        rel_path: p_discard.clone(),
                                        untracked: is_untracked,
                                    },
                                });
                                cx.notify();
                            }),
                        )
                        .child("↺"),
                );
            }
            section = section.child(row);
        }
        section
    }

    /// Open Source Control from the status bar click.
    pub(super) fn open_scm_panel(&mut self, cx: &mut Context<Self>) {
        self.sidebar = SidebarView::SourceControl;
        self.sidebar_visible = true;
        self.refresh_git(cx);
        cx.notify();
    }
}
