//! Activity bar and side bar: Explorer tree, Search results, Source Control.

use std::path::PathBuf;
use std::sync::Arc;

use blenderui::prelude::*;

const MAX_DEBUG_VARIABLE_DEPTH: usize = 32;
const MAX_DEBUG_VARIABLE_ROWS: usize = 512;

use crate::model::document::Position;
use crate::model::syntax::Language;
use crate::model::workspace::{ReplaceSummary, SearchOptions};

use super::icons;
use super::{
    ContextMenuState, ContextMenuTarget, FocusArea, ReplaceJob, ReplaceScheduler, SearchJob,
    SearchScheduler, SidebarView, Workbench,
};

fn parse_search_patterns(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// A small colored file badge (or a generic document icon).
pub(super) fn classic_file_icon(lang: Language) -> Div {
    if lang == Language::Plain {
        div()
            .class("icon")
            .child(img().src("assets/icons/file.svg"))
    } else {
        let class = match lang {
            Language::Rust => "file-badge fi-rust",
            Language::Python => "file-badge fi-python",
            Language::JavaScript => "file-badge fi-js",
            Language::TypeScript => "file-badge fi-ts",
            Language::Json => "file-badge fi-json",
            Language::Toml => "file-badge fi-toml",
            Language::Yaml => "file-badge fi-yaml",
            Language::Markdown => "file-badge fi-md",
            Language::C => "file-badge fi-c",
            Language::Cpp => "file-badge fi-cpp",
            Language::Go => "file-badge fi-go",
            Language::Java => "file-badge fi-java",
            Language::Html => "file-badge fi-html",
            Language::Css => "file-badge fi-css",
            Language::Shell => "file-badge fi-shell",
            Language::Ruby => "file-badge fi-ruby",
            Language::Php => "file-badge fi-php",
            Language::Sql => "file-badge fi-sql",
            Language::Lua => "file-badge fi-lua",
            Language::CSharp => "file-badge fi-csharp",
            Language::Swift => "file-badge fi-swift",
            Language::Xml => "file-badge fi-xml",
            Language::Plain => "file-badge fi-plain",
            Language::Custom(_) => "file-badge fi-plain",
        };
        div()
            .class("icon")
            .child(div().class(class).child(lang.badge()))
    }
}

impl Workbench {
    pub(crate) fn render_activity(&mut self, cx: &mut Context<Self>) -> Div {
        if self.sidebar == SidebarView::ExtensionView {
            self.normalize_extension_sidebar_selection();
        }
        let items: [(SidebarView, &str, &str); 5] = [
            (SidebarView::Explorer, "Explorer", icons::FILES),
            (SidebarView::Search, "Search", icons::SEARCH),
            (SidebarView::SourceControl, "Source Control", icons::SOURCE_CONTROL),
            (SidebarView::Run, "Run", icons::DEBUG_ALT),
            (SidebarView::Extensions, "Extensions", icons::EXTENSIONS),
        ];
        let mut bar = div().class("activity-bar");
        for (view, title, glyph) in items {
            let active = self.sidebar_visible && self.sidebar == view;
            let class = if active {
                "activity-item active"
            } else {
                "activity-item"
            };
            let mut item = div()
                .id(format!("activity-{title}"))
                .class(class)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.sidebar == view && this.sidebar_visible {
                        this.sidebar_visible = false;
                    } else {
                        this.sidebar = view;
                        this.sidebar_visible = true;
                        this.focused_view = None;
                        this.focus = match view {
                            SidebarView::Search => FocusArea::Search,
                            SidebarView::Extensions => FocusArea::ExtensionsSearch,
                            _ => FocusArea::Explorer,
                        };
                        if view == SidebarView::SourceControl {
                            this.refresh_git(cx);
                        }
                    }
                    cx.notify();
                }))
                .child(div().class("activity-indicator"))
                .child(icons::icon(glyph));
            if view == SidebarView::SourceControl {
                let count = self.git_status.change_count();
                if count > 0 {
                    item = item.child(div().class("activity-badge").child(count.to_string()));
                }
            }
            bar = bar.child(item);
        }
        // Extension-contributed activity-bar view containers.
        for container in self.ext_view_containers.clone() {
            if !container.location.is_empty() && container.location != "activitybar" {
                continue;
            }
            let active = self.sidebar_visible
                && self.sidebar == SidebarView::ExtensionView
                && self.ext_sidebar_container == container.id;
            let id = container.id.clone();
            let mut item = div()
                .id(format!("activity-ext-{}", container.id))
                .class(if active {
                    "activity-item active"
                } else {
                    "activity-item"
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.sidebar == SidebarView::ExtensionView
                        && this.sidebar_visible
                        && this.ext_sidebar_container == id
                    {
                        this.sidebar_visible = false;
                    } else {
                        this.sidebar = SidebarView::ExtensionView;
                        this.ext_sidebar_container = id.clone();
                        this.sidebar_visible = true;
                        this.focused_view = None;
                        this.focus = FocusArea::Explorer;
                    }
                    cx.notify();
                }))
                .child(div().class("activity-indicator"));
            if let Some(icon) = self.extension_icon_el(
                container.icon.as_deref(),
                container.icon_name.as_deref(),
                container.extension.as_deref(),
                "activity-mask",
            ) {
                item = item.child(icon);
            } else {
                item = item.child(icons::icon(icons::EXTENSIONS));
            }
            bar = bar.child(item);
        }
        // Bottom items match VS Code: Remote, Accounts, Manage (gear).
        let settings_active = self.settings_open;
        bar = bar
            .child(div().class("activity-spacer"))
            .child(
                div()
                    .id("activity-Remote")
                    .class("activity-item activity-small")
                    .on_click(cx.listener(|this, e: &ClickEvent, window, cx| {
                        let (x, y) = window
                            .bounds_of("activity-Remote")
                            .map(|b| (b.origin.x, b.origin.y + b.size.height))
                            .unwrap_or((e.down.position.x.0, e.down.position.y.0));
                        if !this.open_remote_indicator_menu(x, y, cx) {
                            this.status_message = Some("Remote: not connected".to_string());
                            cx.notify();
                        }
                    }))
                    .child(icons::icon(icons::REMOTE)),
            )
            .child(
                div()
                    .id("activity-Accounts")
                    .class("activity-item activity-small")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.status_message = Some("Accounts: local profile".to_string());
                        cx.notify();
                    }))
                    .child(icons::icon(icons::ACCOUNT)),
            )
            .child(
                div()
                    .id("activity-Settings")
                    .class(if settings_active {
                        "activity-item activity-small active"
                    } else {
                        "activity-item activity-small"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_settings_view(cx);
                    }))
                    .child(div().class("activity-indicator"))
                    .child(icons::icon(icons::SETTINGS_GEAR)),
            );
        bar
    }

    pub(crate) fn render_sidebar(&mut self, cx: &mut Context<Self>) -> Div {
        if self.sidebar == SidebarView::ExtensionView {
            self.normalize_extension_sidebar_selection();
        }
        let title = match self.sidebar {
            SidebarView::Explorer => "Explorer".to_string(),
            SidebarView::Search => "Search".to_string(),
            SidebarView::SourceControl => "Source Control".to_string(),
            SidebarView::Run => "Run and Debug".to_string(),
            SidebarView::Extensions => "Extensions".to_string(),
            SidebarView::ExtensionView => self
                .ext_view_containers
                .iter()
                .find(|c| c.id == self.ext_sidebar_container)
                .map(|c| c.title.clone())
                .unwrap_or_else(|| "Extension".to_string()),
            SidebarView::Settings => "Settings".to_string(),
        };
        let body = match self.sidebar {
            SidebarView::Explorer => self.render_explorer_body(cx),
            SidebarView::Search => self.render_search_body(cx),
            SidebarView::SourceControl => self.render_scm_body(cx),
            SidebarView::Run => self.render_run_body(cx),
            SidebarView::Extensions => self.render_extensions_body(cx),
            SidebarView::ExtensionView => self.render_ext_custom_sidebar_body(cx),
            SidebarView::Settings => self.render_settings_body(cx),
        };
        div()
            .class("sidebar")
            .w(px(self.sidebar_w))
            .child(
                div()
                    .class("sidebar-title")
                    .child(title)
                    .child(
                        div()
                            .id("sidebar-more")
                            .class("sidebar-title-action")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_palette(super::PaletteMode::Command);
                                cx.notify();
                            }))
                            .child(icons::icon(icons::ELLIPSIS)),
                    ),
            )
            .child(body)
    }

    fn render_explorer_body(&mut self, cx: &mut Context<Self>) -> Div {
        if self.workspace.root.is_none() {
            return div().id("explorer-scroll").class("sidebar-body").child(
                div()
                    .class("sidebar-empty")
                    .child("You have not yet opened a folder.")
                    .child(
                        div()
                            .id("explorer-open-folder")
                            .class("btn")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.execute_command("file.open_folder", window, cx);
                            }))
                            .child("Open Folder"),
                    ),
            );
        }

        let folders = self.workspace.folders.clone();
        let single_folder = folders.len() == 1;
        let rows = self.workspace.rows_shared();
        let mut body = div().class("sidebar-body").id("explorer-scroll");

        // Open Editors (like VS Code's Explorer top section).
        let open_docs: Vec<(usize, String, bool, Language, Option<PathBuf>)> = self
            .docs
            .iter()
            .enumerate()
            .map(|(i, open)| {
                (
                    i,
                    self.doc_display_name(i),
                    open.doc.dirty,
                    open.doc.language,
                    open.doc.path.clone(),
                )
            })
            .collect();
        body = body.child(
            div()
                .id("explorer-open-editors")
                .class("section-header")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.focus = FocusArea::Explorer;
                        this.focused_view = None;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .class("chevron")
                        .child(icons::icon(icons::CHEVRON_DOWN)),
                )
                .child("Open Editors"),
        );
        for (idx, name, dirty, lang, path) in open_docs {
            let icon = self.file_icon_for(lang, path.as_deref(), &name);
            let active = !self.settings_open && self.active == Some(idx);
            let mut row_el = div()
                .id(format!("open-editor-{idx}"))
                .class(if active {
                    "tree-row open-editor-row selected"
                } else {
                    "tree-row open-editor-row"
                })
                .pl(px(16.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.settings_open = false;
                        this.keybindings_open = false;
                        this.diff_editor = None;
                        this.merge_editor = None;
                        this.focus = FocusArea::Explorer;
                        this.focused_view = None;
                        this.activate_doc(idx);
                        cx.notify();
                    }),
                );
            if let Some(ctx_path) = path {
                row_el = row_el.on_context_menu(cx.listener(
                    move |this, e: &ContextMenuEvent, _, cx| {
                        cx.stop_propagation();
                        this.focused_view = None;
                        this.select_explorer_single(&ctx_path);
                        this.context_menu = Some(ContextMenuState {
                            x: e.position.x.0,
                            y: e.position.y.0,
                            target: ContextMenuTarget::Explorer {
                                path: ctx_path.clone(),
                                is_dir: false,
                            },
                            submenus: Vec::new(),
                        });
                        cx.notify();
                    },
                ));
            }
            row_el = row_el
                .child(div().class("chevron"))
                .child(icon)
                .child(div().class("tree-label").child(name.clone()))
                .child(div().class("open-editor-dirty").child(if dirty { "●" } else { "" }));
            body = body.child(row_el);
        }

        for (folder_idx, folder) in folders.iter().enumerate() {
            let folder_name = folder.name.clone();
            let folder_path = folder.path.clone();
            let root_drag_over = self.explorer_drag.as_ref().is_some_and(|drag| {
                drag.active
                    && drag
                        .drop_target
                        .as_deref()
                        .is_some_and(|target| target == folder_path.as_path())
            });
            let header_id = if single_folder {
                "explorer-root-header".to_string()
            } else {
                format!("explorer-folder-{folder_idx}")
            };
            let header_class = if single_folder {
                if root_drag_over {
                    "section-header explorer-root-header drag-over"
                } else {
                    "section-header explorer-root-header"
                }
            } else if root_drag_over {
                "section-header explorer-folder-header drag-over"
            } else {
                "section-header explorer-folder-header"
            };
            let header_path = folder_path.clone();
            body = body.child(
                div()
                    .id(header_id)
                    .class(header_class)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.focus = FocusArea::Explorer;
                            this.focused_view = None;
                            cx.notify();
                        }),
                    )
                    .on_context_menu(cx.listener(
                        move |this, e: &ContextMenuEvent, _, cx| {
                            cx.stop_propagation();
                            this.focused_view = None;
                            this.select_explorer_single(&header_path);
                            this.context_menu = Some(ContextMenuState {
                                x: e.position.x.0,
                                y: e.position.y.0,
                                target: ContextMenuTarget::Explorer {
                                    path: header_path.clone(),
                                    is_dir: true,
                                },
                                submenus: Vec::new(),
                            });
                            cx.notify();
                        },
                    ))
                    .child(
                        div()
                            .class("chevron")
                            .child(icons::icon(icons::CHEVRON_DOWN)),
                    )
                    .child(folder_name),
            );

            for row in rows.iter().filter(|row| row.folder == folder_idx) {
                let path = row.path.clone();
                let is_dir = row.is_dir;
                let is_selected = self.explorer_is_selected(row.path.as_path());
                let dragging = self.explorer_drag.as_ref().is_some_and(|drag| {
                    drag.active && drag.sources.iter().any(|source| source == &path)
                });
                let drag_over = self.explorer_drag.as_ref().is_some_and(|drag| {
                    drag.active
                        && drag
                            .drop_target
                            .as_deref()
                            .is_some_and(|target| target == path.as_path())
                });
                let mut class = String::from("tree-row");
                if is_selected {
                    class.push_str(" selected");
                }
                if dragging {
                    class.push_str(" dragging");
                }
                if drag_over {
                    class.push_str(" drag-over");
                }
                let pad = 8.0 + row.depth as f32 * 12.0;
                let rel = self.rel_path(&path);
                let id = if single_folder {
                    format!("tree-{rel}")
                } else {
                    format!("tree-{folder_idx}-{rel}")
                };
                let lang = Language::from_path(&path);
                let ctx_path = path.clone();
                let drag_path = path.clone();
                let click_path = path.clone();

                let mut row_el = div()
                    .id(id)
                    .class(class)
                    .pl(px(pad))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            this.select_explorer_row(&drag_path, e.modifiers);
                            this.begin_explorer_drag(&drag_path, e.position.x.0, e.position.y.0);
                            cx.notify();
                        }),
                    )
                    .on_click(cx.listener(move |this, e: &ClickEvent, _, cx| {
                        if this.explorer_drag_suppress_click {
                            this.explorer_drag_suppress_click = false;
                            return;
                        }
                        if e.down.modifiers.control || e.down.modifiers.shift {
                            return;
                        }
                        this.activate_explorer_row(&click_path, is_dir);
                        cx.notify();
                    }))
                    .on_context_menu(cx.listener(
                        move |this, e: &ContextMenuEvent, _, cx| {
                            cx.stop_propagation();
                            this.open_explorer_context(
                                ctx_path.clone(),
                                is_dir,
                                e.position.x.0,
                                e.position.y.0,
                            );
                            cx.notify();
                        },
                    ));

                if is_dir {
                    let chev = if row.expanded {
                        icons::CHEVRON_DOWN
                    } else {
                        icons::CHEVRON_RIGHT
                    };
                    row_el = row_el
                        .child(div().class("chevron").child(icons::icon(chev)))
                        .child(self.folder_icon_for(&row.name, row.expanded))
                        .child(div().class("tree-label").child(row.name.clone()));
                } else {
                    let icon = self.file_icon_for(lang, Some(row.path.as_path()), &row.name);
                    row_el = row_el
                        .child(div().class("chevron"))
                        .child(icon)
                        .child(div().class("tree-label").child(row.name.clone()));
                }
                body = body.child(row_el);
            }
        }
        let ext_views = self.render_ext_explorer_views(cx);
        body = body.child(ext_views);
        body = body.child(
            div()
                .class("sidebar-footer-sections")
                .child(
                    div()
                        .id("explorer-outline")
                        .class("section-header collapsed")
                        .child(
                            div()
                                .class("chevron")
                                .child(icons::icon(icons::CHEVRON_RIGHT)),
                        )
                        .child("Outline"),
                )
                .child(
                    div()
                        .id("explorer-timeline")
                        .class("section-header collapsed")
                        .child(
                            div()
                                .class("chevron")
                                .child(icons::icon(icons::CHEVRON_RIGHT)),
                        )
                        .child("Timeline"),
                ),
        );
        body
    }

    fn render_run_body(&mut self, cx: &mut Context<Self>) -> Div {
        let mut body = div().id("run-scroll").class("sidebar-body");
        if self.debug.configs.is_empty() {
            let mut empty = div()
                .class("sidebar-empty run-empty")
                .child(div().class("run-hero-title").child("Run and Debug"));
            if let Some(err) = &self.debug.config_error {
                empty = empty.child(div().class("run-error").child(err.clone()));
            }
            empty = empty.child(
                div()
                    .id("run-start")
                    .class("run-primary-btn")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.debug_run_start(false, cx);
                    }))
                    .child(icons::icon_class(icons::PLAY, "run-play"))
                    .child("Run and Debug"),
            );
            empty = empty.child(
                div()
                    .class("settings-hint")
                    .child("No launch configurations yet. Add a .vscode/launch.json or .bucode/launch.json configuration to start a debug session."),
            );
            empty = empty.child(
                div()
                    .id("run-add-config")
                    .class("btn secondary")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.debug_open_launch_json(window, cx);
                    }))
                    .child("Add Configuration..."),
            );
            if let Some(welcome) = self.render_ext_welcome("workbench.debug.welcome", cx) {
                empty = empty.child(welcome);
            }
            let ext_views = self.render_ext_container_views("debug", cx);
            return body.child(empty).child(ext_views);
        }

        let configs = self.debug.configs.clone();
        let selected = self.debug.selected;
        body = body.child(
            div()
                .class("run-section-label")
                .child("Run and Debug"),
        );
        for (i, config) in configs.iter().enumerate() {
            let is_selected = i == selected;
            let play_id = if is_selected {
                "run-start".to_string()
            } else {
                format!("run-config-run-{i}")
            };
            let mut row = div()
                .id(format!("run-config-{i}"))
                .class(if is_selected {
                    "run-config-row selected"
                } else {
                    "run-config-row"
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.debug.selected = i;
                    this.refresh_launch_configs();
                    this.debug.selected = i.min(this.debug.configs.len().saturating_sub(1));
                    cx.notify();
                }))
                .child(
                    div()
                        .id(play_id)
                        .class("run-config-play")
                        .title("Start Debugging (F5)")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.debug.selected = i;
                                this.start_debugging(false, cx);
                            }),
                        )
                        .child(icons::icon(icons::PLAY)),
                )
                .child(
                    div()
                        .class("run-config-name")
                        .child(config.name.clone()),
                )
                .child(
                    div()
                        .class("run-config-type")
                        .child(config.kind.clone()),
                );
            if selected == i {
                row = row.child(div().class("run-config-selected-dot").child("●"));
            }
            body = body.child(row);
        }
        body = body.child(
            div()
                .id("run-add-config")
                .class("run-side-action")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.debug_open_launch_json(window, cx);
                }))
                .child("+ Add Configuration"),
        );

        if let Some(name) = self.debug.session_name.clone() {
            if self.debug.is_active() || self.debug.status == super::DebugStatus::Terminated {
                let status_text = match self.debug.status {
                    super::DebugStatus::Starting => "Starting debug session...",
                    super::DebugStatus::Running => "Running",
                    super::DebugStatus::Paused => match self.debug.stop_reason.as_deref() {
                        Some("step") => "Paused on step",
                        Some("exception") => "Paused on exception",
                        Some("pause") => "Paused",
                        Some("entry") => "Paused on entry",
                        Some(reason) if !reason.is_empty() => "Paused on breakpoint",
                        _ => "Paused",
                    },
                    super::DebugStatus::Terminated => "Session ended",
                    super::DebugStatus::Idle => "Idle",
                };
                let dot_class = match self.debug.status {
                    super::DebugStatus::Paused => "run-session-dot paused",
                    super::DebugStatus::Running => "run-session-dot running",
                    super::DebugStatus::Terminated => "run-session-dot ended",
                    _ => "run-session-dot",
                };
                let primary_selected = self.debug.selected_session.is_none();
                body = body.child(
                    div()
                        .id("run-session-status")
                        .class(if primary_selected {
                            "run-session selected"
                        } else {
                            "run-session"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.debug_select_session(None, cx);
                        }))
                        .child(div().class(dot_class))
                        .child(
                            div()
                                .class("run-session-text")
                                .child(span().class("run-session-name").child(name))
                                .child(span().class("run-session-state").child(status_text)),
                        ),
                );
                for ci in 0..self.debug.compound_children.len() {
                    let (child_name, child_status_text) = {
                        let child = &self.debug.compound_children[ci];
                        let status_text = match child.status {
                            super::DebugStatus::Starting => "starting",
                            super::DebugStatus::Running => "running",
                            super::DebugStatus::Paused => match child.stop_reason.as_deref() {
                                Some("step") => "paused on step",
                                Some("entry") => "paused on entry",
                                _ => "paused",
                            },
                            super::DebugStatus::Terminated => "ended",
                            super::DebugStatus::Idle => "idle",
                        };
                        (child.name.clone(), status_text)
                    };
                    let child_selected = self.debug.selected_session == Some(ci);
                    body = body.child(
                        div()
                            .id(format!("run-session-child-{ci}"))
                            .class(if child_selected {
                                "run-session-child selected"
                            } else {
                                "run-session-child"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.debug_select_session(Some(ci), cx);
                            }))
                            .child(span().class("run-session-name").child(child_name))
                            .child(span().class("run-session-state").child(child_status_text)),
                    );
                }
            }
        }

        if self.debug.is_active() {
            // VARIABLES
            body = body.child(
                div()
                    .id("run-variables")
                    .class("section-header run-section")
                    .child(div().class("chevron").child(icons::icon(icons::CHEVRON_DOWN)))
                    .child("Variables"),
            );
            let (selected_paused, selected_scopes) = if let Some(child) =
                self.debug.selected_child()
            {
                (
                    child.status == super::DebugStatus::Paused,
                    child.scopes.clone(),
                )
            } else {
                (self.debug.is_paused(), self.debug.scopes.clone())
            };
            if selected_paused {
                let scopes = selected_scopes;
                if scopes.is_empty() {
                    body = body.child(
                        div()
                            .class("run-empty-row")
                            .child("No scopes returned by the debug adapter."),
                    );
                }
                for (si, scope) in scopes.iter().enumerate() {
                    body = body.child(
                        div()
                            .id(format!("run-scope-{si}"))
                            .class("run-scope")
                            .child(icons::icon(icons::CHEVRON_DOWN))
                            .child(
                                span()
                                    .id(format!("debug-scope-{si}"))
                                    .class("run-scope-name")
                                    .child(scope.name.clone()),
                            ),
                    );
                    let vars_empty = self
                        .debug
                        .selected_variables(scope.variables_reference)
                        .is_none_or(Vec::is_empty);
                    if vars_empty {
                        body = body.child(
                            div()
                                .class("run-empty-row")
                                .child(if scope.expensive {
                                    "(scope not loaded)"
                                } else {
                                    "No variables"
                                }),
                        );
                    }
                    let mut ancestors = Vec::new();
                    let mut rows = MAX_DEBUG_VARIABLE_ROWS;
                    body = self.render_debug_variable_rows(
                        body,
                        scope.variables_reference,
                        scope.variables_reference,
                        0,
                        &si.to_string(),
                        &mut ancestors,
                        &mut rows,
                        cx,
                    );
                }
            } else {
                body = body.child(
                    div()
                        .class("run-empty-row")
                        .child("Variables are shown when execution pauses."),
                );
            }

            // WATCH
            body = body.child(
                div()
                    .id("run-watch")
                    .class("section-header run-section")
                    .child(div().class("chevron").child(icons::icon(icons::CHEVRON_DOWN)))
                    .child("Watch")
                    .child(
                        div()
                            .id("debug-watch-add")
                            .class("debug-row-action debug-watch-add")
                            .title("Add Watch Expression")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.debug_prompt_add_watch();
                                cx.notify();
                            }))
                            .child("+"),
                    ),
            );
            if self.debug.watch.is_empty() {
                body = body.child(div().class("run-empty-row").child("No watch expressions"));
            } else {
                let watch = self.debug.watch.clone();
                let active = self.debug.is_active();
                let paused = self.debug.is_paused();
                for (i, entry) in watch.into_iter().enumerate() {
                    let (value, value_class) = match &entry.value {
                        Some(value) if entry.error => (value.clone(), "debug-watch-value error"),
                        Some(value) => (value.clone(), "debug-watch-value"),
                        None if paused => ("not available".to_string(), "debug-watch-value dim"),
                        None if active => ("—".to_string(), "debug-watch-value dim"),
                        None => (String::new(), "debug-watch-value dim"),
                    };
                    let expression = entry.expression.clone();
                    let edit_expression = entry.expression.clone();
                    let watch_ref = entry.variables_reference;
                    let has_children = watch_ref > 0;
                    let expanded = has_children
                        && self.debug.expanded_vars.contains(&watch_ref);
                    let expand_glyph = if has_children {
                        if expanded {
                            icons::CHEVRON_DOWN
                        } else {
                            icons::CHEVRON_RIGHT
                        }
                    } else {
                        ""
                    };
                    let mut row = div()
                        .id(format!("watch-row-{i}"))
                        .class("debug-watch-row")
                        .child(
                            span()
                                .id(format!("watch-expand-{i}"))
                                .class(if has_children { "codicon var-expand" } else { "var-expand" })
                                .child(expand_glyph),
                        )
                        .child(span().class("debug-watch-expr").child(expression))
                        .child(span().class("debug-watch-eq").child("="))
                        .child(span().class(value_class).child(value))
                        .child(
                            div()
                                .id(format!("watch-edit-{i}"))
                                .class("debug-row-action")
                                .title("Edit Watch Expression")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.debug_prompt_edit_watch(i, &edit_expression, cx);
                                    cx.notify();
                                }))
                                .child(icons::icon(icons::EDIT)),
                        )
                        .child(
                            div()
                                .id(format!("watch-remove-{i}"))
                                .class("debug-row-action")
                                .title("Remove Watch Expression")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.debug_remove_watch(i, cx);
                                    cx.notify();
                                }))
                                .child(icons::icon(icons::CLOSE)),
                        );
                    if has_children {
                        row = row.on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.debug_toggle_watch_variable_expansion(watch_ref, cx);
                        }));
                    }
                    body = body.child(row);
                    if expanded {
                        let mut ancestors = Vec::new();
                        let mut rows = MAX_DEBUG_VARIABLE_ROWS;
                        body = self.render_debug_variable_rows(
                            body,
                            watch_ref,
                            watch_ref,
                            0,
                            &format!("watch-{i}"),
                            &mut ancestors,
                            &mut rows,
                            cx,
                        );
                    }
                }
            }

            // CALL STACK
            body = body.child(
                div()
                    .id("run-callstack")
                    .class("section-header run-section")
                    .child(div().class("chevron").child(icons::icon(icons::CHEVRON_DOWN)))
                    .child("Call Stack"),
            );
            let (stack_paused, frames, selected_frame) = if let Some(child) =
                self.debug.selected_child()
            {
                (
                    child.status == super::DebugStatus::Paused,
                    child.stack.clone(),
                    child.selected_frame,
                )
            } else {
                (
                    self.debug.is_paused(),
                    self.debug.stack.clone(),
                    self.debug.selected_frame,
                )
            };
            if stack_paused && !frames.is_empty() {
                for (fi, frame) in frames.iter().enumerate() {
                    let selected = selected_frame == Some(frame.id);
                    let location = match &frame.source {
                        Some(path) => format!(
                            "{}:{}",
                            path.file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                            frame.line + 1
                        ),
                        None => format!("line {}", frame.line + 1),
                    };
                    let frame_id = frame.id;
                    body = body.child(
                        div()
                            .id(format!("run-frame-{fi}"))
                            .class(if selected {
                                "run-frame selected"
                            } else {
                                "run-frame"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.debug_select_frame(frame_id, cx);
                            }))
                            .child(
                                div()
                                    .id(format!("debug-frame-{fi}"))
                                    .class("run-frame-inner")
                                    .child(span().class("run-frame-name").child(frame.name.clone()))
                                    .child(span().class("run-frame-location").child(location)),
                            ),
                    );
                }
            } else {
                body = body.child(div().class("run-empty-row").child("Not paused"));
            }
        }

        // BREAKPOINTS (shown whenever configured, even without a session)
        let bps = self.debug.breakpoints.all();
        if self.debug.is_active()
            || !self.debug.configs.is_empty()
            || !bps.is_empty()
            || !self.debug.function_breakpoints.is_empty()
            || !self.debug.data_breakpoints.is_empty()
            || !self.debug.exception_filters.is_empty()
        {
            body = body.child(
                div()
                    .id("run-breakpoints")
                    .class("section-header run-section")
                    .child(div().class("chevron").child(icons::icon(icons::CHEVRON_DOWN)))
                    .child(format!("Breakpoints {}", bps.len())),
            );
            if bps.is_empty() {
                body = body.child(div().class("run-empty-row").child("No breakpoints"));
            }
            let session_live = self.debug.is_active();
            for (bi, bp) in bps.into_iter().enumerate() {
                let column = bp.column;
                let label = match column {
                    Some(column) => format!(
                        "{}:{}:{}",
                        bp.path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| bp.path.display().to_string()),
                        bp.line + 1,
                        column + 1
                    ),
                    None => format!(
                        "{}:{}",
                        bp.path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| bp.path.display().to_string()),
                        bp.line + 1
                    ),
                };
                let line = bp.line;
                let path_row = bp.path.clone();
                let path_toggle = bp.path.clone();
                let path_remove = bp.path.clone();
                let meta = [
                    bp.condition
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| format!("if {s}")),
                    bp.hit_condition
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| format!("hit {s}")),
                    bp.log_message
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| format!("log {s}")),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
                let check_class = if bp.enabled {
                    "debug-checkbox checked"
                } else {
                    "debug-checkbox"
                };
                let check_mark = if bp.enabled { icons::icon(icons::CHECK) } else { div() };
                let dot_class = if !bp.enabled {
                    "run-bp-dot muted"
                } else if session_live && !bp.verified {
                    "run-bp-dot unverified"
                } else {
                    "run-bp-dot"
                };
                body = body.child(
                    div()
                        .id(format!("run-breakpoint-{bi}"))
                        .class("run-breakpoint")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.with_cursor_history(|this| {
                                this.load_file(&path_row);
                                if let Some(open) = this.active_doc_mut() {
                                    let line = line.min(open.doc.line_count().saturating_sub(1));
                                    let col = column.unwrap_or(0).min(open.doc.line_len(line));
                                    open.doc.set_cursor(Position::new(line, col), false);
                                }
                                this.ensure_cursor_visible();
                                this.focus = FocusArea::Editor;
                            });
                            cx.notify();
                        }))
                        .child(
                            div()
                                .id(format!("bp-row-{bi}"))
                                .class("run-breakpoint-inner")
                                .child(
                                    div()
                                        .id(format!("bp-toggle-{bi}"))
                                        .class(check_class)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.debug_toggle_breakpoint_enabled_at(
                                                &path_toggle,
                                                line,
                                                column,
                                                cx,
                                            );
                                            cx.notify();
                                        }))
                                        .child(check_mark),
                                )
                                .child(span().class(dot_class).child("●"))
                                .child(span().class("run-bp-label").child(label))
                                .child(
                                    span()
                                        .id(format!("bp-meta-{bi}"))
                                        .class("run-bp-meta")
                                        .child(meta),
                                )
                                .child(
                                    div()
                                        .id(format!("bp-remove-{bi}"))
                                        .class("debug-row-action")
                                        .title("Remove Breakpoint")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.debug_remove_breakpoint_at(
                                                &path_remove,
                                                line,
                                                column,
                                                cx,
                                            );
                                            cx.notify();
                                        }))
                                        .child(icons::icon(icons::CLOSE)),
                                ),
                        ),
                );
            }

            // Function and data breakpoint controls.
            body = body.child(
                div()
                    .class("run-breakpoint-actions")
                    .child(
                        div()
                            .id("debug-add-inline-breakpoint")
                            .class("run-side-action")
                            .title("Add Inline Breakpoint")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.debug_add_inline_breakpoint_at_cursor(cx);
                                cx.notify();
                            }))
                            .child("+ Inline Breakpoint"),
                    )
                    .child(
                        div()
                            .id("debug-add-function-breakpoint")
                            .class("run-side-action")
                            .title("Add Function Breakpoint")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.debug_prompt_add_function_breakpoint();
                                cx.notify();
                            }))
                            .child("+ Function Breakpoint"),
                    )
                    .child(
                        div()
                            .id("debug-add-data-breakpoint")
                            .class("run-side-action")
                            .title("Add Data Breakpoint")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.debug_prompt_add_data_breakpoint();
                                cx.notify();
                            }))
                            .child("+ Data Breakpoint"),
                    ),
            );
            let function_bps = self.debug.function_breakpoints.clone();
            for (fi, bp) in function_bps.iter().enumerate() {
                let check_class = if bp.enabled {
                    "debug-checkbox checked"
                } else {
                    "debug-checkbox"
                };
                let check_mark = if bp.enabled { icons::icon(icons::CHECK) } else { div() };
                let dot_class = if !bp.enabled {
                    "run-bp-dot muted"
                } else if self.debug.is_active() && !bp.verified {
                    "run-bp-dot unverified"
                } else {
                    "run-bp-dot"
                };
                let meta = bp
                    .condition
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("if {s}"))
                    .unwrap_or_default();
                let message = bp.message.clone().unwrap_or_default();
                body = body.child(
                    div()
                        .id(format!("run-function-breakpoint-{fi}"))
                        .class("run-breakpoint")
                        .child(
                            div()
                                .id(format!("fnbp-row-{fi}"))
                                .class("run-breakpoint-inner")
                                .child(
                                    div()
                                        .id(format!("fnbp-toggle-{fi}"))
                                        .class(check_class)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.debug_toggle_function_breakpoint(fi, cx);
                                            cx.notify();
                                        }))
                                        .child(check_mark),
                                )
                                .child(span().class(dot_class).child("●"))
                                .child(
                                    span()
                                        .class("run-bp-label")
                                        .child(format!("ƒ {}", bp.name)),
                                )
                                .child(
                                    span()
                                        .id(format!("bp-fn-meta-{fi}"))
                                        .class("run-bp-meta")
                                        .child(if message.is_empty() {
                                            meta
                                        } else if meta.is_empty() {
                                            message
                                        } else {
                                            format!("{meta} · {message}")
                                        }),
                                )
                                .child(
                                    div()
                                        .id(format!("bp-fn-cond-{fi}"))
                                        .class("debug-row-action")
                                        .title("Edit Condition")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.debug_prompt_edit_function_condition(fi, cx);
                                            cx.notify();
                                        }))
                                        .child(icons::icon(icons::EDIT)),
                                )
                                .child(
                                    div()
                                        .id(format!("bp-fn-remove-{fi}"))
                                        .class("debug-row-action")
                                        .title("Remove Function Breakpoint")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.debug_remove_function_breakpoint(fi, cx);
                                            cx.notify();
                                        }))
                                        .child(icons::icon(icons::CLOSE)),
                                ),
                        ),
                );
            }
            let data_bps = self.debug.data_breakpoints.clone();
            for (di, bp) in data_bps.iter().enumerate() {
                let check_class = if bp.enabled {
                    "debug-checkbox checked"
                } else {
                    "debug-checkbox"
                };
                let check_mark = if bp.enabled { icons::icon(icons::CHECK) } else { div() };
                let dot_class = if !bp.enabled {
                    "run-bp-dot muted"
                } else if self.debug.is_active() && !bp.verified {
                    "run-bp-dot unverified"
                } else {
                    "run-bp-dot"
                };
                let meta = match &bp.access_type {
                    Some(access) => format!("{} · {access}", bp.data_id),
                    None => bp.data_id.clone(),
                };
                body = body.child(
                    div()
                        .id(format!("run-data-breakpoint-{di}"))
                        .class("run-breakpoint")
                        .child(
                            div()
                                .id(format!("dbp-row-{di}"))
                                .class("run-breakpoint-inner")
                                .child(
                                    div()
                                        .id(format!("dbp-toggle-{di}"))
                                        .class(check_class)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.debug_toggle_data_breakpoint(di, cx);
                                            cx.notify();
                                        }))
                                        .child(check_mark),
                                )
                                .child(span().class(dot_class).child("●"))
                                .child(
                                    span()
                                        .class("run-bp-label")
                                        .child(bp.description.clone()),
                                )
                                .child(
                                    span()
                                        .id(format!("bp-data-meta-{di}"))
                                        .class("run-bp-meta")
                                        .child(meta),
                                )
                                .child(
                                    div()
                                        .id(format!("bp-data-remove-{di}"))
                                        .class("debug-row-action")
                                        .title("Remove Data Breakpoint")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.debug_remove_data_breakpoint(di, cx);
                                            cx.notify();
                                        }))
                                        .child(icons::icon(icons::CLOSE)),
                                ),
                        ),
                );
            }
        }

        if !self.debug.exception_filters.is_empty() {
            body = body.child(
                div()
                    .id("run-exception-filters")
                    .class("section-header run-section")
                    .child(div().class("chevron").child(icons::icon(icons::CHEVRON_DOWN)))
                    .child("Exception Breakpoints"),
            );
            let filters = self.debug.exception_filters.clone();
            for (fi, filter) in filters.iter().enumerate() {
                let check_class = if filter.selected {
                    "debug-checkbox checked"
                } else {
                    "debug-checkbox"
                };
                let check_mark = if filter.selected { icons::icon(icons::CHECK) } else { div() };
                let meta = filter.condition_description.clone().unwrap_or_default();
                body = body.child(
                    div()
                        .id(format!("run-exception-filter-{fi}"))
                        .class("run-exception-row")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.debug_toggle_exception_filter(fi, cx);
                            cx.notify();
                        }))
                        .child(
                            div()
                                .id(format!("exception-toggle-{fi}"))
                                .class(check_class)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.debug_toggle_exception_filter(fi, cx);
                                    cx.notify();
                                }))
                                .child(check_mark),
                        )
                        .child(span().class("run-bp-label").child(filter.label.clone()))
                        .child(span().class("run-bp-meta").child(meta)),
                );
            }
        }
        let ext_views = self.render_ext_container_views("debug", cx);
        body.child(ext_views)
    }

    fn render_debug_variable_rows(
        &mut self,
        mut body: Div,
        variables_ref: i64,
        target_ref: i64,
        depth: usize,
        path_prefix: &str,
        ancestors: &mut Vec<i64>,
        rows_left: &mut usize,
        cx: &mut Context<Self>,
    ) -> Div {
        if depth > MAX_DEBUG_VARIABLE_DEPTH
            || *rows_left == 0
            || ancestors.contains(&variables_ref)
        {
            return body;
        }
        ancestors.push(variables_ref);
        let vars = self
            .debug
            .selected_variables(variables_ref)
            .cloned()
            .unwrap_or_default();
        for (vi, var) in vars.iter().enumerate() {
            if *rows_left == 0 {
                break;
            }
            *rows_left = rows_left.saturating_sub(1);
            let item_path = format!("{path_prefix}-{vi}");
            let has_children = var.variables_reference > 0;
            let is_expanded = has_children
                && self
                    .debug
                    .selected_is_expanded(var.variables_reference);
            let child_ref = var.variables_reference;
            let expand_glyph = if has_children {
                if is_expanded {
                    icons::CHEVRON_DOWN
                } else {
                    icons::CHEVRON_RIGHT
                }
            } else {
                ""
            };
            let indent = 32.0 + depth as f32 * 12.0;
            let mut inner = div()
                .id(format!("var-{item_path}"))
                .class("debug-var-row")
                .child(
                    span()
                        .id(format!("var-expand-{item_path}"))
                        .class(if has_children { "codicon var-expand" } else { "var-expand" })
                        .child(expand_glyph),
                )
                .child(span().class("run-var-name").child(var.name.clone()))
                .child(span().class("run-var-eq").child(" = "))
                .child(span().class("run-var-value").child(var.value.clone()));
            if let Some(kind) = &var.kind {
                inner = inner.child(span().class("run-var-type").child(kind.clone()));
            }
            let set_name = var.name.clone();
            let set_value = var.value.clone();
            inner = inner.child(
                div()
                    .id(format!("var-set-{item_path}"))
                    .class("debug-row-action var-set-action")
                    .title("Set Value")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.debug_prompt_set_variable(
                            target_ref,
                            &set_name,
                            &set_value,
                            cx,
                        );
                    }))
                    .child(icons::icon(icons::EDIT)),
            );
            let data_name = var.name.clone();
            inner = inner.child(
                div()
                    .id(format!("var-data-{item_path}"))
                    .class("debug-row-action var-data-action")
                    .title("Break on Value Change")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.debug_request_data_breakpoint(
                            Some(target_ref),
                            &data_name,
                            cx,
                        );
                        cx.notify();
                    }))
                    .child(icons::icon(icons::DEBUG_BREAKPOINT_DATA)),
            );
            if has_children {
                inner = inner.on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.debug_toggle_variable_expansion(child_ref, cx);
                }));
            }
            body = body.child(
                div()
                    .id(format!("run-var-{item_path}"))
                    .class("run-variable")
                    .pl(px(indent))
                    .child(inner),
            );
            if is_expanded {
                body = self.render_debug_variable_rows(
                    body,
                    child_ref,
                    child_ref,
                    depth + 1,
                    &item_path,
                    ancestors,
                    rows_left,
                    cx,
                );
            }
        }
        ancestors.pop();
        if let Some((loaded, total)) = self.debug.selected_has_more_variables(variables_ref) {
            let loading = self.debug.selected_paging_loading(variables_ref);
            let label = if loading {
                format!("Loading… ({loaded} of {total})")
            } else {
                format!("Show more ({loaded} of {total})")
            };
            let more_ref = variables_ref;
            let indent = 32.0 + depth as f32 * 12.0;
            body = body.child(
                div()
                    .id(format!("var-more-{path_prefix}"))
                    .class("run-variable var-more")
                    .pl(px(indent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.debug_load_more_variables(more_ref, cx);
                    }))
                    .child(
                        div()
                            .class("debug-var-row var-more-row")
                            .child(span().class("codicon var-expand").child(icons::ELLIPSIS))
                            .child(span().class("run-var-name").child(label)),
                    ),
            );
        }
        body
    }

    pub(crate) fn render_debug_toolbar(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        if !self.debug.is_active() {
            return None;
        }
        let paused = self.debug.selected_is_paused();
        let x = (self.geom.vp_x + self.geom.vp_w / 2.0 - 150.0).max(12.0);
        let mut bar = div()
            .id("debug-toolbar")
            .class("debug-toolbar")
            .left(px(x))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().class("debug-drag").child("⠿"));
        if paused {
            bar = bar.child(
                div()
                    .id("debug-continue")
                    .class("debug-btn debug-continue")
                    .title("Continue (F5)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.debug_continue(cx);
                    }))
                    .child(icons::icon(icons::DEBUG_CONTINUE)),
            );
        } else {
            bar = bar.child(
                div()
                    .id("debug-pause")
                    .class("debug-btn")
                    .title("Pause (F6)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.debug_pause(cx);
                    }))
                    .child(icons::icon(icons::DEBUG_PAUSE)),
            );
        }
        let step = |id: &'static str, glyph: &'static str, title: &'static str, action: u8| {
            let mut b = div()
                .id(id)
                .class(if paused {
                    "debug-btn"
                } else {
                    "debug-btn disabled"
                })
                .title(title)
                .child(icons::icon(glyph));
            if paused {
                b = b.on_click(cx.listener(move |this, _, _, cx| match action {
                    0 => this.debug_step_over(cx),
                    1 => this.debug_step_into(cx),
                    _ => this.debug_step_out(cx),
                }));
            }
            b
        };
        bar = bar
            .child(step("debug-step-over", icons::DEBUG_STEP_OVER, "Step Over (F10)", 0))
            .child(step("debug-step-into", icons::DEBUG_STEP_INTO, "Step Into (F11)", 1))
            .child(step("debug-step-out", icons::DEBUG_STEP_OUT, "Step Out (Shift+F11)", 2))
            .child(
                div()
                    .id("debug-restart")
                    .class("debug-btn")
                    .title("Restart (Ctrl+Shift+F5)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.debug_restart(cx);
                    }))
                    .child(icons::icon(icons::DEBUG_RESTART)),
            )
            .child(
                div()
                    .id("debug-stop")
                    .class("debug-btn debug-stop")
                    .title("Stop (Shift+F5)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.debug_stop(cx);
                    }))
                    .child(icons::icon(icons::DEBUG_STOP)),
            );
        Some(bar)
    }

    fn render_search_body(&mut self, cx: &mut Context<Self>) -> Div {
        let focused = self.focus == FocusArea::Search;
        let query_focused = focused && self.search_field == super::SearchField::Query;
        let replace_focused = focused && self.search_field == super::SearchField::Replace;
        let include_focused = focused && self.search_field == super::SearchField::Include;
        let exclude_focused = focused && self.search_field == super::SearchField::Exclude;
        let box_class = if query_focused {
            "search-box focus"
        } else {
            "search-box"
        };
        let mut input = span().class(if self.search_query.is_empty() {
            "search-input placeholder"
        } else {
            "search-input"
        });
        if self.search_query.is_empty() {
            input = input.child("Search");
        } else {
            input = input.child(self.search_query.clone());
        }
        if query_focused {
            input = input.child(span().class("caret").child(""));
        }
        let box_el = div()
            .id("search-input-box")
            .class(box_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::Search;
                    this.search_field = super::SearchField::Query;
                    cx.notify();
                }),
            )
            .child(input);

        let replace_box = if self.search_replace_open {
            let replace_class = if replace_focused {
                "search-box search-replace-box focus"
            } else {
                "search-box search-replace-box"
            };
            let mut replace_input = span().class(if self.search_replace.is_empty() {
                "search-input placeholder"
            } else {
                "search-input"
            });
            if self.search_replace.is_empty() {
                replace_input = replace_input.child("Replace");
            } else {
                replace_input = replace_input.child(self.search_replace.clone());
            }
            if replace_focused {
                replace_input = replace_input.child(span().class("caret").child(""));
            }
            Some(
                div()
                    .id("search-replace-box")
                    .class(replace_class)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.focus = FocusArea::Search;
                            this.search_field = super::SearchField::Replace;
                            cx.notify();
                        }),
                    )
                    .child(replace_input),
            )
        } else {
            None
        };

        let has_query = !self.search_query.trim().is_empty();
        let case_on = self.search_case_sensitive;
        let word_on = self.search_whole_word;
        let regex_on = self.search_regex;
        let preserve_case_on = self.search_preserve_case;
        let replace_open = self.search_replace_open;
        let options = div()
            .class("search-options")
            .child(
                div()
                    .id("search-case")
                    .class(if case_on {
                        "search-option active"
                    } else {
                        "search-option"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.search_case_sensitive = !this.search_case_sensitive;
                        if !this.search_query.trim().is_empty() {
                            this.run_search(cx);
                        }
                        cx.notify();
                    }))
                    .child("Aa"),
            )
            .child(
                div()
                    .id("search-word")
                    .class(if word_on {
                        "search-option active"
                    } else {
                        "search-option"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.search_whole_word = !this.search_whole_word;
                        if !this.search_query.trim().is_empty() {
                            this.run_search(cx);
                        }
                        cx.notify();
                    }))
                    .child("ab"),
            )
            .child(
                div()
                    .id("search-regex")
                    .class(if regex_on {
                        "search-option active"
                    } else {
                        "search-option"
                    })
                    .title("Use Regular Expression")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.search_regex = !this.search_regex;
                        if !this.search_query.trim().is_empty() {
                            this.run_search(cx);
                        }
                        cx.notify();
                    }))
                    .child(".*"),
            )
            .child(
                div()
                    .id("search-replace-toggle")
                    .class(if replace_open {
                        "search-option active"
                    } else {
                        "search-option"
                    })
                    .title("Toggle Replace")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.search_replace_open = !this.search_replace_open;
                        if !this.search_replace_open
                            && this.search_field == super::SearchField::Replace
                        {
                            this.search_field = super::SearchField::Query;
                        }
                        cx.notify();
                    }))
                    .child("Replace"),
            )
            .child(
                div()
                    .id("search-preserve-case")
                    .class(if preserve_case_on {
                        "search-option active"
                    } else {
                        "search-option"
                    })
                    .title("Preserve Case")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.search_preserve_case = !this.search_preserve_case;
                        cx.notify();
                    }))
                    .child("AB"),
            );
        let options = if replace_open {
            options.child(
                div()
                    .id("search-replace-all")
                    .class(if self.search_replacing {
                        "search-option search-replace-all disabled"
                    } else {
                        "search-option search-replace-all"
                    })
                    .title("Replace All (Ctrl+Alt+Enter)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.run_replace_all(cx);
                        cx.notify();
                    }))
                    .child("Replace All"),
            )
        } else {
            options
        };

        let include_class = if include_focused {
            "search-box search-filter-box focus"
        } else {
            "search-box search-filter-box"
        };
        let mut include_text = span().class(if self.search_include.is_empty() {
            "search-input placeholder"
        } else {
            "search-input"
        });
        if self.search_include.is_empty() {
            include_text = include_text.child("files to include");
        } else {
            include_text = include_text.child(self.search_include.clone());
        }
        if include_focused {
            include_text = include_text.child(span().class("caret").child(""));
        }
        let include_box = div()
            .id("search-include-box")
            .class(include_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::Search;
                    this.search_field = super::SearchField::Include;
                    cx.notify();
                }),
            )
            .child(include_text);
        let exclude_class = if exclude_focused {
            "search-box search-filter-box focus"
        } else {
            "search-box search-filter-box"
        };
        let mut exclude_text = span().class(if self.search_exclude.is_empty() {
            "search-input placeholder"
        } else {
            "search-input"
        });
        if self.search_exclude.is_empty() {
            exclude_text = exclude_text.child("files to exclude");
        } else {
            exclude_text = exclude_text.child(self.search_exclude.clone());
        }
        if exclude_focused {
            exclude_text = exclude_text.child(span().class("caret").child(""));
        }
        let exclude_box = div()
            .id("search-exclude-box")
            .class(exclude_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::Search;
                    this.search_field = super::SearchField::Exclude;
                    cx.notify();
                }),
            )
            .child(exclude_text);
        let filters = div()
            .class("search-filter-row")
            .child(include_box)
            .child(exclude_box);
        let mut body = div()
            .class("sidebar-body")
            .id("search-scroll")
            .child(box_el);
        if let Some(replace_box) = replace_box {
            body = body.child(replace_box);
        }
        body = body.child(options).child(filters);

        if self.search_replacing {
            body = body.child(
                div()
                    .id("search-replacing")
                    .class("sidebar-empty")
                    .child("Replacing..."),
            );
            return body;
        }
        if self.search_running {
            body = body.child(div().class("sidebar-empty").child("Searching..."));
            return body;
        }
        if !self.search_searched || !has_query {
            body = body.child(
                div()
                    .class("sidebar-empty")
                    .child("Type to search across the workspace (live results)."),
            );
            return body;
        }
        if let Some(error) = &self.search_error {
            body = body.child(
                div()
                    .id("search-error")
                    .class("sidebar-empty search-error")
                    .child(error.clone()),
            );
            return body;
        }
        if self.search_results.is_empty() {
            body = body.child(
                div()
                    .class("sidebar-empty")
                    .child(format!("No results found for '{}'.", self.search_query)),
            );
            return body;
        }
        let total = self.search_results.len();
        body = body.child(div().class("search-meta").child(format!(
            "{total}{} results",
            if total >= 300 { "+" } else { "" }
        )));

        let results = &self.search_results;
        let mut i = 0;
        while i < results.len() {
            let path = results[i].path.clone();
            let lang = Language::from_path(&path);
            let rel = self.rel_path(&path);
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let icon = self.file_icon_for(lang, Some(&path), &name);
            body = body.child(
                div()
                    .class("search-file")
                    .child(icon)
                    .child(span().class("tree-label").child(rel)),
            );
            while i < results.len() && results[i].path == path {
                let p = results[i].path.clone();
                let line = results[i].line;
                let col = results[i].col;
                let preview = &results[i].preview;
                let hit_id = format!("search-hit-{i}");
                body = body.child(
                    div()
                        .id(hit_id)
                        .class("search-hit")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.with_cursor_history(|this| {
                                let target = p.canonicalize().unwrap_or_else(|_| p.clone());
                                this.load_file(&target);
                                let opened = this
                                    .active_doc()
                                    .and_then(|open| open.doc.path.as_deref())
                                    .is_some_and(|active| active == target.as_path());
                                if opened {
                                    this.refresh_active_wrap();
                                    if let Some(open) = this.active_doc_mut() {
                                        let line_count = open.doc.line_count();
                                        let l = line.min(line_count.saturating_sub(1));
                                        let c = col.min(open.doc.line_len(l));
                                        open.doc.set_cursor(
                                            crate::model::document::Position::new(l, c),
                                            false,
                                        );
                                        let row = open
                                            .wrap
                                            .as_ref()
                                            .and_then(|w| w.row_of_position(l, c))
                                            .map(|(r, _)| r)
                                            .unwrap_or(l);
                                        open.scroll_y =
                                            (row as f32 * super::LINE_H - 80.0).max(0.0);
                                    }
                                    this.ensure_cursor_visible();
                                    this.clamp_scroll();
                                }
                                this.focus = FocusArea::Editor;
                            });
                            cx.notify();
                        }))
                        .child(span().class("hit-line").child(format!("{}", line + 1)))
                        .child(span().class("hit-text").child(preview.clone())),
                );
                i += 1;
            }
        }
        body
    }

    /// Cancel any in-flight search and clear its results.
    pub(crate) fn invalidate_search(&mut self) {
        self.search_generation = self.search_generation.wrapping_add(1);
        self.search_token.fetch_add(
            1,
            std::sync::atomic::Ordering::SeqCst,
        );
        self.search_searched = false;
        self.search_running = false;
        self.search_results.clear();
        self.search_error = None;
    }

    /// Run the workspace search on a worker thread; results arrive through
    /// the UI channel and are applied only if they match the latest query.
    pub(crate) fn run_search(&mut self, cx: &mut Context<Self>) {
        self.search_generation = self.search_generation.wrapping_add(1);
        let generation = self.search_generation;
        let token = self
            .search_token
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let query = self.search_query.clone();
        self.search_results.clear();
        let Some(root) = self.workspace.root.clone() else {
            self.search_running = false;
            self.search_searched = false;
            return;
        };
        if query.trim().is_empty() {
            self.search_running = false;
            self.search_searched = false;
            return;
        }
        self.search_searched = true;
        self.search_running = true;
        self.search_error = None;
        let excludes = self.settings.search_exclude.clone();
        let options = SearchOptions {
            case_sensitive: self.search_case_sensitive,
            whole_word: self.search_whole_word,
            regex: self.search_regex,
            include: parse_search_patterns(&self.search_include),
            exclude: parse_search_patterns(&self.search_exclude),
        };
        let files = self.search_files_snapshot();
        if self.search_scheduler.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            let sender = cx.ui_sender();
            let weak = cx.weak_entity();
            let shared_token = self.search_token.clone();
            match std::thread::Builder::new()
                .name("bucode-search".into())
                .spawn(move || super::search_worker(rx, sender, weak, shared_token))
            {
                Ok(handle) => {
                    self.search_scheduler = Some(SearchScheduler::new(tx, handle));
                }
                Err(error) => {
                    self.search_running = false;
                    self.search_error = Some(format!("Search worker failed: {error}"));
                    return;
                }
            }
        }
        let job = SearchJob {
            root,
            files,
            query,
            excludes,
            options,
            token,
            generation,
        };
        let sent = self
            .search_scheduler
            .as_ref()
            .is_some_and(|scheduler| scheduler.schedule(job));
        if !sent {
            if let Some(mut scheduler) = self.search_scheduler.take() {
                scheduler.shutdown();
            }
            self.search_running = false;
            self.search_error = Some("Search worker stopped".into());
        }
    }

    fn search_files_snapshot(&mut self) -> Arc<Vec<PathBuf>> {
        let file_generation = self.workspace.file_index_generation;
        match &self.search_files_cache {
            Some((cached_generation, files)) if *cached_generation == file_generation => {
                Arc::clone(files)
            }
            _ => {
                let files: Arc<Vec<PathBuf>> = Arc::new(
                    self.workspace
                        .file_index
                        .iter()
                        .take(20_000)
                        .cloned()
                        .collect(),
                );
                self.search_files_cache = Some((file_generation, Arc::clone(&files)));
                files
            }
        }
    }

    /// Replace all workspace matches on a background worker. Any in-flight
    /// search is cancelled so stale hits cannot overwrite the refreshed list.
    pub(crate) fn run_replace_all(&mut self, cx: &mut Context<Self>) {
        if self.search_replacing {
            return;
        }
        let query = self.search_query.clone();
        if query.trim().is_empty() {
            self.status_message = Some("Nothing to replace".into());
            return;
        }
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("No workspace folder".into());
            return;
        };
        self.search_generation = self.search_generation.wrapping_add(1);
        self.search_token
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.search_running = false;
        self.search_replace_generation = self.search_replace_generation.wrapping_add(1);
        let generation = self.search_replace_generation;
        let token = self
            .search_replace_token
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let excludes = self.settings.search_exclude.clone();
        let options = SearchOptions {
            case_sensitive: self.search_case_sensitive,
            whole_word: self.search_whole_word,
            regex: self.search_regex,
            include: parse_search_patterns(&self.search_include),
            exclude: parse_search_patterns(&self.search_exclude),
        };
        let files = self.search_files_snapshot();
        if self.search_replace_scheduler.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            let sender = cx.ui_sender();
            let weak = cx.weak_entity();
            let shared_token = self.search_replace_token.clone();
            match std::thread::Builder::new()
                .name("bucode-replace".into())
                .spawn(move || super::replace_worker(rx, sender, weak, shared_token))
            {
                Ok(handle) => {
                    self.search_replace_scheduler =
                        Some(ReplaceScheduler::new(tx, handle));
                }
                Err(error) => {
                    self.search_replacing = false;
                    self.search_error = Some(format!("Replace worker failed: {error}"));
                    return;
                }
            }
        }
        self.search_replacing = true;
        self.search_error = None;
        let job = ReplaceJob {
            root,
            files,
            query,
            replacement: self.search_replace.clone(),
            excludes,
            options,
            preserve_case: self.search_preserve_case,
            token,
            generation,
        };
        let sent = self
            .search_replace_scheduler
            .as_ref()
            .is_some_and(|scheduler| scheduler.schedule(job));
        if !sent {
            if let Some(mut scheduler) = self.search_replace_scheduler.take() {
                scheduler.shutdown();
            }
            self.search_replacing = false;
            self.search_error = Some("Replace worker stopped".into());
        }
    }

    /// Apply a completed workspace replace: reload clean open documents from
    /// disk, warn on dirty buffers, report the count, and refresh results.
    pub(crate) fn finish_replace_all(
        &mut self,
        result: Result<ReplaceSummary, String>,
        cx: &mut Context<Self>,
    ) {
        self.search_replacing = false;
        match result {
            Err(error) => {
                self.search_error = Some(error.clone());
                self.search_searched = true;
                self.status_message = Some(error);
            }
            Ok(summary) => {
                let changed = summary.changed_files;
                let mut warning = None;
                for idx in 0..self.docs.len() {
                    if self.docs[idx].restore_token.is_some() {
                        continue;
                    }
                    let Some(path) = self.docs[idx].doc.path.clone() else {
                        continue;
                    };
                    let key = Self::diag_key(&path);
                    if !changed
                        .iter()
                        .any(|changed_path| changed_path == &path || Self::diag_key(changed_path) == key)
                    {
                        continue;
                    }
                    if self.docs[idx].doc.dirty {
                        warning = Some(format!(
                            "{} changed on disk; keeping unsaved buffer",
                            self.docs[idx].doc.name()
                        ));
                        continue;
                    }
                    match self.docs[idx].doc.revert_from_disk() {
                        Ok(true) => {
                            self.docs[idx].reset_caches_after_reload();
                            self.clear_doc_backup(idx);
                            let lang = self.docs[idx].doc.language;
                            self.lsp_did_close(&path, lang);
                            self.lsp_did_open(idx);
                            self.find.index = 0;
                            self.ensure_cursor_visible();
                            self.schedule_session_save();
                        }
                        Ok(false) => {}
                        Err(error) => {
                            warning = Some(format!("Reload failed: {error}"));
                        }
                    }
                }
                let files = changed.len();
                let count = summary.replacements;
                if let Some(first_error) = summary.errors.first() {
                    self.search_error = Some(format!("Replace failed: {first_error}"));
                    self.search_searched = true;
                    self.status_message = Some(format!("Replace failed: {first_error}"));
                } else {
                    self.status_message = Some(match warning {
                        Some(warning) => warning,
                        None => format!(
                            "Replaced {count} occurrence{} across {files} file{}",
                            if count == 1 { "" } else { "s" },
                            if files == 1 { "" } else { "s" }
                        ),
                    });
                    if !self.search_query.trim().is_empty() && self.workspace.root.is_some() {
                        self.run_search(cx);
                    }
                }
            }
        }
    }
}
