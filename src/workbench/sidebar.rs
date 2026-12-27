//! Activity bar and side bar: Explorer tree, Search results, Source Control.

use std::path::PathBuf;
use std::thread;

use blenderui::prelude::*;

use crate::model::document::Position;
use crate::model::syntax::Language;
use crate::model::workspace::search_text_in_files;

use super::{
    ContextMenuState, ContextMenuTarget, FocusArea, SidebarView, Workbench,
};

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
        let items: [(SidebarView, &str, &str); 5] = [
            (
                SidebarView::Explorer,
                "Explorer",
                "assets/icons/explorer.svg",
            ),
            (SidebarView::Search, "Search", "assets/icons/search.svg"),
            (
                SidebarView::SourceControl,
                "Source Control",
                "assets/icons/git.svg",
            ),
            (SidebarView::Run, "Run", "assets/icons/run.svg"),
            (
                SidebarView::Extensions,
                "Extensions",
                "assets/icons/extensions.svg",
            ),
        ];
        let mut bar = div().class("activity-bar");
        for (view, title, icon) in items {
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
                .child(img().src(icon));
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
                        this.focus = FocusArea::Explorer;
                    }
                    cx.notify();
                }))
                .child(div().class("activity-indicator"));
            if let Some(icon) = container.icon.as_ref().filter(|p| p.exists()) {
                item = item.child(img().src(icon.to_string_lossy().into_owned()));
            } else {
                let letter = container
                    .title
                    .chars()
                    .find(|c| c.is_alphanumeric())
                    .map(|c| c.to_ascii_uppercase().to_string())
                    .unwrap_or_else(|| "E".to_string());
                item = item.child(div().class("ext-activity-glyph").child(letter));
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
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.status_message = Some("Remote: not connected".to_string());
                        cx.notify();
                    }))
                    .child(img().src("assets/icons/remote.svg")),
            )
            .child(
                div()
                    .id("activity-Accounts")
                    .class("activity-item activity-small")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.status_message = Some("Accounts: local profile".to_string());
                        cx.notify();
                    }))
                    .child(img().src("assets/icons/accounts.svg")),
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
                    .child(img().src("assets/icons/settings.svg")),
            );
        bar
    }

    pub(crate) fn render_sidebar(&mut self, cx: &mut Context<Self>) -> Div {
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
                            .child("···"),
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

        let root_name = self.workspace.root_name.clone();
        let rows = self.workspace.rows_shared();
        let selected = self.workspace.selected.clone();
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
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .class("chevron")
                        .child(img().src("assets/icons/chevron-down.svg")),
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
                        this.focus = FocusArea::Explorer;
                        this.activate_doc(idx);
                        cx.notify();
                    }),
                );
            if let Some(ctx_path) = path {
                row_el = row_el.on_context_menu(cx.listener(
                    move |this, e: &ContextMenuEvent, _, cx| {
                        cx.stop_propagation();
                        this.focus = FocusArea::Explorer;
                        this.context_menu = Some(ContextMenuState {
                            x: e.position.x.0,
                            y: e.position.y.0,
                            target: ContextMenuTarget::Explorer {
                                path: ctx_path.clone(),
                                is_dir: false,
                            },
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

        body = body.child(
            div()
                .class("section-header explorer-root-header")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.focus = FocusArea::Explorer;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .class("chevron")
                        .child(img().src("assets/icons/chevron-down.svg")),
                )
                .child(root_name),
        );

        for row in rows.iter() {
            let path = row.path.clone();
            let is_dir = row.is_dir;
            let is_selected = selected.as_deref() == Some(row.path.as_path());
            let class = if is_selected {
                "tree-row selected"
            } else {
                "tree-row"
            };
            let pad = 8.0 + row.depth as f32 * 12.0;
            let id = format!("tree-{}", self.rel_path(&path));
            let lang = Language::from_path(&path);
            let ctx_path = path.clone();

            let mut row_el = div()
                .id(id)
                .class(class)
                .pl(px(pad))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.focus = FocusArea::Explorer;
                        if is_dir {
                            this.workspace.toggle_dir(&path);
                        } else {
                            this.load_file(&path);
                        }
                        cx.notify();
                    }),
                )
                .on_context_menu(cx.listener(
                    move |this, e: &ContextMenuEvent, _, cx| {
                        cx.stop_propagation();
                        this.focus = FocusArea::Explorer;
                        this.context_menu = Some(ContextMenuState {
                            x: e.position.x.0,
                            y: e.position.y.0,
                            target: ContextMenuTarget::Explorer {
                                path: ctx_path.clone(),
                                is_dir,
                            },
                        });
                        cx.notify();
                    },
                ));

            if is_dir {
                let chev = if row.expanded {
                    "assets/icons/chevron-down.svg"
                } else {
                    "assets/icons/chevron-right.svg"
                };
                row_el = row_el
                    .child(div().class("chevron").child(img().src(chev)))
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
                                .child(img().src("assets/icons/chevron-right.svg")),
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
                                .child(img().src("assets/icons/chevron-right.svg")),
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
                    .child(span().class("run-play").child("▶"))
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
            return body.child(empty);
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
                        .child("▶"),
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
                body = body.child(
                    div()
                        .id("run-session-status")
                        .class("run-session")
                        .child(div().class(dot_class))
                        .child(
                            div()
                                .class("run-session-text")
                                .child(span().class("run-session-name").child(name))
                                .child(span().class("run-session-state").child(status_text)),
                        ),
                );
            }
        }

        if self.debug.is_active() {
            // VARIABLES
            body = body.child(
                div()
                    .id("run-variables")
                    .class("section-header run-section")
                    .child(div().class("chevron").child("▾"))
                    .child("Variables"),
            );
            if self.debug.is_paused() {
                let scopes = self.debug.scopes.clone();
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
                            .child("▾")
                            .child(
                                span()
                                    .id(format!("debug-scope-{si}"))
                                    .class("run-scope-name")
                                    .child(scope.name.clone()),
                            ),
                    );
                    let vars = self
                        .debug
                        .variables
                        .get(&scope.variables_reference)
                        .cloned()
                        .unwrap_or_default();
                    if vars.is_empty() {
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
                    for (vi, var) in vars.iter().enumerate() {
                        let mut inner = div()
                            .id(format!("var-{si}-{vi}"))
                            .class("debug-var-row")
                            .child(span().class("run-var-name").child(var.name.clone()))
                            .child(span().class("run-var-eq").child(" = "))
                            .child(span().class("run-var-value").child(var.value.clone()));
                        if let Some(kind) = &var.kind {
                            inner = inner.child(span().class("run-var-type").child(kind.clone()));
                        }
                        body = body.child(
                            div()
                                .id(format!("run-var-{si}-{vi}"))
                                .class("run-variable")
                                .child(inner),
                        );
                    }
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
                    .child(div().class("chevron").child("▾"))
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
                    body = body.child(
                        div()
                            .id(format!("watch-row-{i}"))
                            .class("debug-watch-row")
                            .child(span().class("debug-watch-expr").child(entry.expression))
                            .child(span().class("debug-watch-eq").child("="))
                            .child(span().class(value_class).child(value))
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
                                    .child("×"),
                            ),
                    );
                }
            }

            // CALL STACK
            body = body.child(
                div()
                    .id("run-callstack")
                    .class("section-header run-section")
                    .child(div().class("chevron").child("▾"))
                    .child("Call Stack"),
            );
            if self.debug.is_paused() && !self.debug.stack.is_empty() {
                let frames = self.debug.stack.clone();
                let selected_frame = self.debug.selected_frame;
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
        if !bps.is_empty() || self.debug.is_active() {
            body = body.child(
                div()
                    .id("run-breakpoints")
                    .class("section-header run-section")
                    .child(div().class("chevron").child("▾"))
                    .child(format!("Breakpoints {}", bps.len())),
            );
            if bps.is_empty() {
                body = body.child(div().class("run-empty-row").child("No breakpoints"));
            }
            let session_live = self.debug.is_active();
            for (bi, bp) in bps.into_iter().enumerate() {
                let label = format!(
                    "{}:{}",
                    bp.path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| bp.path.display().to_string()),
                    bp.line + 1
                );
                let line = bp.line;
                let path_row = bp.path.clone();
                let path_toggle = bp.path.clone();
                let path_remove = bp.path.clone();
                let check_class = if bp.enabled {
                    "debug-checkbox checked"
                } else {
                    "debug-checkbox"
                };
                let check_mark = if bp.enabled { "✓" } else { "" };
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
                            this.load_file(&path_row);
                            if let Some(open) = this.active_doc_mut() {
                                let line = line.min(open.doc.line_count().saturating_sub(1));
                                open.doc.set_cursor(Position::new(line, 0), false);
                            }
                            this.ensure_cursor_visible();
                            this.focus = FocusArea::Editor;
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
                                            this.debug_toggle_breakpoint_enabled(
                                                &path_toggle,
                                                line,
                                                cx,
                                            );
                                            cx.notify();
                                        }))
                                        .child(check_mark),
                                )
                                .child(span().class(dot_class).child("●"))
                                .child(span().class("run-bp-label").child(label))
                                .child(
                                    div()
                                        .id(format!("bp-remove-{bi}"))
                                        .class("debug-row-action")
                                        .title("Remove Breakpoint")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.debug_remove_breakpoint(&path_remove, line, cx);
                                            cx.notify();
                                        }))
                                        .child("×"),
                                ),
                        ),
                );
            }
        }
        body
    }

    pub(crate) fn render_debug_toolbar(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        if !self.debug.is_active() {
            return None;
        }
        let paused = self.debug.is_paused();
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
                    .child("▶"),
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
                    .child("⏸"),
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
                .child(glyph);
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
            .child(step("debug-step-over", "↷", "Step Over (F10)", 0))
            .child(step("debug-step-into", "↓", "Step Into (F11)", 1))
            .child(step("debug-step-out", "↑", "Step Out (Shift+F11)", 2))
            .child(
                div()
                    .id("debug-restart")
                    .class("debug-btn")
                    .title("Restart (Ctrl+Shift+F5)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.debug_restart(cx);
                    }))
                    .child("↻"),
            )
            .child(
                div()
                    .id("debug-stop")
                    .class("debug-btn debug-stop")
                    .title("Stop (Shift+F5)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.debug_stop(cx);
                    }))
                    .child("■"),
            );
        Some(bar)
    }

    fn render_search_body(&mut self, cx: &mut Context<Self>) -> Div {
        let focused = self.focus == FocusArea::Search;
        let box_class = if focused {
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
        if focused {
            input = input.child(span().class("caret").child(""));
        }
        let box_el = div()
            .id("search-input-box")
            .class(box_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::Search;
                    cx.notify();
                }),
            )
            .child(input);

        let has_query = !self.search_query.trim().is_empty();
        let case_on = self.search_case_sensitive;
        let word_on = self.search_whole_word;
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
            );
        let mut body = div()
            .class("sidebar-body")
            .id("search-scroll")
            .child(box_el)
            .child(options);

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
                            this.load_file(&p);
                            if let Some(open) = this.active_doc_mut() {
                                open.doc.set_cursor(
                                    crate::model::document::Position::new(line, col),
                                    false,
                                );
                                open.scroll_y = (line as f32 * super::LINE_H - 80.0).max(0.0);
                            }
                            this.focus = FocusArea::Editor;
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
        let shared_token = self.search_token.clone();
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
        let excludes = self.settings.search_exclude.clone();
        let case_sensitive = self.search_case_sensitive;
        let whole_word = self.search_whole_word;
        let files: Vec<PathBuf> = self
            .workspace
            .file_index
            .iter()
            .take(20_000)
            .cloned()
            .collect();
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let _ = thread::Builder::new()
            .name("bucode-search".into())
            .spawn(move || {
                // Coalesce rapid keystrokes: only the latest query scans.
                thread::sleep(std::time::Duration::from_millis(80));
                if shared_token.load(std::sync::atomic::Ordering::SeqCst) != token {
                    return;
                }
                let hits = search_text_in_files(
                    &root,
                    &files,
                    &query,
                    300,
                    &excludes,
                    case_sensitive,
                    whole_word,
                );
                if shared_token.load(std::sync::atomic::Ordering::SeqCst) != token {
                    return;
                }
                let count = hits.len();
                sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        if generation == wb.search_generation {
                            wb.search_results = hits;
                            wb.search_running = false;
                            wb.search_searched = true;
                            wb.status_message = Some(format!(
                                "Search: {count} result{}",
                                if count == 1 { "" } else { "s" }
                            ));
                        }
                        cx.notify();
                    });
                });
            });
    }
}
