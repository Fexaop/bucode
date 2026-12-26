//! Activity bar and side bar: Explorer tree, Search results, Source Control.

use std::thread;

use blenderui::prelude::*;

use crate::model::syntax::Language;
use crate::model::workspace::search_text_options;

use super::{FocusArea, SidebarView, Workbench};

pub(super) fn lang_class(lang: Language) -> &'static str {
    match lang {
        Language::Rust => "fi-rust",
        Language::Python => "fi-python",
        Language::JavaScript => "fi-js",
        Language::TypeScript => "fi-ts",
        Language::Json => "fi-json",
        Language::Toml => "fi-toml",
        Language::Yaml => "fi-yaml",
        Language::Markdown => "fi-md",
        Language::C => "fi-c",
        Language::Cpp => "fi-cpp",
        Language::Go => "fi-go",
        Language::Java => "fi-java",
        Language::Html => "fi-html",
        Language::Css => "fi-css",
        Language::Shell => "fi-shell",
        Language::Ruby => "fi-ruby",
        Language::Php => "fi-php",
        Language::Sql => "fi-sql",
        Language::Lua => "fi-lua",
        Language::CSharp => "fi-csharp",
        Language::Swift => "fi-swift",
        Language::Xml => "fi-xml",
        Language::Plain => "fi-plain",
    }
}

/// A small colored file badge (or a generic document icon).
pub(super) fn classic_file_icon(lang: Language) -> Div {
    if lang == Language::Plain {
        div()
            .class("icon")
            .child(img().src("assets/icons/file.svg"))
    } else {
        div().class("icon").child(
            div()
                .class(format!("file-badge {}", lang_class(lang)))
                .child(lang.badge()),
        )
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
            (
                SidebarView::RunDebug,
                "Run and Debug",
                "assets/icons/debug.svg",
            ),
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
        // VS Code places the Manage / Settings gear at the bottom of the
        // activity bar, separated from the views.
        let settings_active = self.settings_open;
        bar = bar
            .child(div().class("activity-spacer"))
            .child(
                div()
                    .id("activity-Settings")
                    .class(if settings_active {
                        "activity-item active"
                    } else {
                        "activity-item"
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
            SidebarView::Explorer => "Explorer",
            SidebarView::Search => "Search",
            SidebarView::SourceControl => "Source Control",
            SidebarView::RunDebug => "Run and Debug",
            SidebarView::Extensions => "Extensions",
            SidebarView::Settings => "Settings",
        };
        let body = match self.sidebar {
            SidebarView::Explorer => self.render_explorer_body(cx),
            SidebarView::Search => self.render_search_body(cx),
            SidebarView::SourceControl => self.render_scm_body(cx),
            SidebarView::RunDebug => self.render_run_debug_body(cx),
            SidebarView::Extensions => self.render_extensions_body(cx),
            SidebarView::Settings => self.render_settings_body(cx),
        };
        div()
            .class("sidebar")
            .style(format!("width: {}px;", self.sidebar_w))
            .child(div().class("sidebar-title").child(title.to_uppercase()))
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
        let rows = self.workspace.rows();
        let selected = self.workspace.selected.clone();
        let mut body = div().class("sidebar-body").id("explorer-scroll");
        body = body.child(
            div()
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
                .child(root_name.to_uppercase()),
        );

        for row in rows {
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

            let mut row_el = div()
                .id(id)
                .class(class)
                .css("padding-left", format!("{pad}px"))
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
                );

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
        body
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

        let results = self.search_results.clone();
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
                let hit = results[i].clone();
                let p = hit.path.clone();
                let line = hit.line;
                let col = hit.col;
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
                        .child(span().class("hit-line").child(format!("{}", hit.line + 1)))
                        .child(span().class("hit-text").child(hit.preview.clone())),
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
                let hits = search_text_options(
                    &root,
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
