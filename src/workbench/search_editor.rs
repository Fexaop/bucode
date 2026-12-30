//! Search editor: a dedicated global tab for workspace text search.
//!
//! The workspace search engine and background worker are shared with the
//! sidebar search view (`sidebar.rs` and `search_worker` in `mod.rs`); this
//! module owns the reusable global editor tab, its focus/key handling, and
//! result navigation.

use blenderui::prelude::*;

use crate::model::syntax::Language;
use crate::model::workspace::{SearchHit, SearchOptions};

use super::icons;
use super::{
    FocusArea, SearchJob, SearchJobTarget, SearchScheduler, Workbench,
};

/// Focused field inside the search editor form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchEditorField {
    Query,
    Include,
    Exclude,
}

impl Default for SearchEditorField {
    fn default() -> Self {
        SearchEditorField::Query
    }
}

/// State for the reusable search editor global tab.
#[derive(Clone, Debug, Default)]
pub struct SearchEditorState {
    pub query: String,
    pub include: String,
    pub exclude: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub results: Vec<SearchHit>,
    pub searched: bool,
    pub running: bool,
    pub error: Option<String>,
    pub focus_field: SearchEditorField,
    pub active_hit: Option<usize>,
}

impl SearchEditorState {
    fn field_mut(&mut self) -> &mut String {
        match self.focus_field {
            SearchEditorField::Query => &mut self.query,
            SearchEditorField::Include => &mut self.include,
            SearchEditorField::Exclude => &mut self.exclude,
        }
    }
}

impl Workbench {
    fn clear_other_global_views_for_search_editor(&mut self) {
        self.collapse_split_for_global_view();
        self.settings_open = false;
        self.keybindings_open = false;
        self.keybinding_recording = None;
        self.active_webview = None;
        self.diff_editor = None;
        self.merge_editor = None;
    }

    /// Open the reusable Search editor tab. A new tab inherits the sidebar
    /// search query and options when one is present; an existing tab keeps
    /// its current state and simply regains focus.
    pub fn open_search_editor(&mut self, cx: &mut Context<Self>) {
        self.clear_other_global_views_for_search_editor();
        let mut created = false;
        if self.search_editor.is_none() {
            created = true;
            let mut state = SearchEditorState::default();
            if !self.search_query.trim().is_empty() {
                state.query = self.search_query.clone();
                state.include = self.search_include.clone();
                state.exclude = self.search_exclude.clone();
                state.case_sensitive = self.search_case_sensitive;
                state.whole_word = self.search_whole_word;
                state.regex = self.search_regex;
            }
            self.search_editor = Some(state);
        }
        if let Some(editor) = self.search_editor.as_mut() {
            editor.focus_field = SearchEditorField::Query;
        }
        self.focus = FocusArea::SearchEditor;
        if created
            && self
                .search_editor
                .as_ref()
                .is_some_and(|editor| !editor.query.trim().is_empty())
        {
            self.run_search_editor(cx);
        }
        cx.notify();
    }

    /// Open a fresh Search editor with an empty query.
    pub fn open_search_editor_new(&mut self, cx: &mut Context<Self>) {
        self.dismiss_search_editor();
        self.clear_other_global_views_for_search_editor();
        self.search_editor = Some(SearchEditorState::default());
        self.focus = FocusArea::SearchEditor;
        cx.notify();
    }

    /// Open the Search editor prefilled with a query (used by command args,
    /// extensions, and tests).
    pub fn open_search_editor_with_query(&mut self, query: &str, cx: &mut Context<Self>) {
        self.clear_other_global_views_for_search_editor();
        let mut state = self.search_editor.take().unwrap_or_default();
        state.query = query.to_string();
        state.results.clear();
        state.searched = false;
        state.running = false;
        state.error = None;
        state.active_hit = None;
        state.focus_field = SearchEditorField::Query;
        self.search_editor = Some(state);
        self.focus = FocusArea::SearchEditor;
        if !query.trim().is_empty() {
            self.run_search_editor(cx);
        }
        cx.notify();
    }

    /// Close the Search editor tab and cancel any in-flight scan.
    pub fn close_search_editor(&mut self, cx: &mut Context<Self>) {
        self.dismiss_search_editor();
        if self.focus == FocusArea::SearchEditor {
            self.focus = FocusArea::Editor;
        }
        cx.notify();
    }

    /// Drop the Search editor state when another global view or document
    /// takes over the editor area. Cancels the active scan if one is running.
    pub(super) fn dismiss_search_editor(&mut self) {
        if self.search_editor.take().is_some() {
            self.search_editor_generation = self.search_editor_generation.wrapping_add(1);
            self.search_editor_token
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Cancel the current Search editor scan and clear its results while
    /// keeping the query and filters.
    fn invalidate_search_editor(&mut self) {
        self.search_editor_generation = self.search_editor_generation.wrapping_add(1);
        self.search_editor_token
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(editor) = self.search_editor.as_mut() {
            editor.searched = false;
            editor.running = false;
            editor.results.clear();
            editor.error = None;
            editor.active_hit = None;
        }
    }

    /// Clear results and cancel any in-flight Search editor scan.
    pub fn clear_search_editor(&mut self, cx: &mut Context<Self>) {
        if self.search_editor.is_some() {
            self.invalidate_search_editor();
        }
        cx.notify();
    }

    /// Re-run the active Search editor query.
    pub fn refresh_search_editor(&mut self, cx: &mut Context<Self>) {
        if self.search_editor.is_none() {
            self.open_search_editor(cx);
            return;
        }
        self.run_search_editor(cx);
        cx.notify();
    }

    /// Run the Search editor's current query on the shared workspace search
    /// worker. Results are applied only if they match the latest generation.
    pub(crate) fn run_search_editor(&mut self, cx: &mut Context<Self>) {
        self.search_editor_generation = self.search_editor_generation.wrapping_add(1);
        let generation = self.search_editor_generation;
        let token = self
            .search_editor_token
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let Some(root) = self.workspace.root.clone() else {
            if let Some(editor) = self.search_editor.as_mut() {
                editor.results.clear();
                editor.running = false;
                editor.searched = false;
                editor.active_hit = None;
            }
            return;
        };
        let (query, options) = {
            let Some(editor) = self.search_editor.as_mut() else {
                return;
            };
            editor.results.clear();
            editor.active_hit = None;
            if editor.query.trim().is_empty() {
                editor.running = false;
                editor.searched = false;
                editor.error = None;
                return;
            }
            editor.searched = true;
            editor.running = true;
            editor.error = None;
            let options = SearchOptions {
                case_sensitive: editor.case_sensitive,
                whole_word: editor.whole_word,
                regex: editor.regex,
                include: super::sidebar::parse_search_patterns(&editor.include),
                exclude: super::sidebar::parse_search_patterns(&editor.exclude),
            };
            (editor.query.clone(), options)
        };
        let excludes = self.settings.search_exclude.clone();
        let files = self.search_files_snapshot();
        if self.search_editor_scheduler.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            let sender = cx.ui_sender();
            let weak = cx.weak_entity();
            let shared_token = self.search_editor_token.clone();
            match std::thread::Builder::new()
                .name("bucode-search-editor".into())
                .spawn(move || super::search_worker(rx, sender, weak, shared_token))
            {
                Ok(handle) => {
                    self.search_editor_scheduler =
                        Some(SearchScheduler::new(tx, handle));
                }
                Err(error) => {
                    if let Some(editor) = self.search_editor.as_mut() {
                        editor.running = false;
                        editor.error = Some(format!("Search worker failed: {error}"));
                    }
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
            target: SearchJobTarget::SearchEditor,
        };
        let sent = self
            .search_editor_scheduler
            .as_ref()
            .is_some_and(|scheduler| scheduler.schedule(job));
        if !sent {
            if let Some(mut scheduler) = self.search_editor_scheduler.take() {
                scheduler.shutdown();
            }
            if let Some(editor) = self.search_editor.as_mut() {
                editor.running = false;
                editor.error = Some("Search worker stopped".into());
            }
        }
    }

    /// Open a Search editor result hit in the editor area.
    pub(super) fn open_search_editor_hit(&mut self, index: usize) {
        let Some((path, line, col)) = self
            .search_editor
            .as_ref()
            .and_then(|editor| editor.results.get(index))
            .map(|hit| (hit.path.clone(), hit.line, hit.col))
        else {
            return;
        };
        self.with_cursor_history(|this| {
            let target = path.canonicalize().unwrap_or_else(|_| path.clone());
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
                    open.scroll_y = (row as f32 * super::LINE_H - 80.0).max(0.0);
                }
                this.ensure_cursor_visible();
                this.clamp_scroll();
            }
            this.focus = FocusArea::Editor;
        });
    }

    pub(super) fn search_editor_key(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = window;
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers;
        let mut changed = false;
        let mut run = false;
        match key {
            "Escape" => {
                self.focus = FocusArea::Editor;
            }
            "Tab" | "ISO_Left_Tab" | "BackTab" => {
                let fields = [
                    SearchEditorField::Query,
                    SearchEditorField::Include,
                    SearchEditorField::Exclude,
                ];
                let backwards = key != "Tab" || mods.shift;
                if let Some(editor) = self.search_editor.as_mut() {
                    let idx = fields
                        .iter()
                        .position(|field| *field == editor.focus_field)
                        .unwrap_or(0);
                    let next = if backwards {
                        (idx + fields.len() - 1) % fields.len()
                    } else {
                        (idx + 1) % fields.len()
                    };
                    editor.focus_field = fields[next];
                }
                cx.notify();
                return;
            }
            "Return" | "KP_Enter" => {
                run = true;
            }
            "BackSpace" => {
                if let Some(editor) = self.search_editor.as_mut() {
                    let buffer = editor.field_mut();
                    if mods.control || mods.alt {
                        super::delete_word_backward(buffer);
                    } else {
                        buffer.pop();
                    }
                }
                changed = true;
            }
            "Delete" if mods.control => {
                if let Some(editor) = self.search_editor.as_mut() {
                    super::delete_word_forward(editor.field_mut());
                }
                changed = true;
            }
            "space" => {
                if !mods.control && !mods.alt {
                    if let Some(editor) = self.search_editor.as_mut() {
                        editor.field_mut().push(' ');
                    }
                    changed = true;
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            if let Some(editor) = self.search_editor.as_mut() {
                                editor.field_mut().push_str(ch);
                            }
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed || run {
            if self
                .search_editor
                .as_ref()
                .is_some_and(|editor| editor.query.trim().is_empty())
            {
                self.invalidate_search_editor();
            } else {
                self.run_search_editor(cx);
            }
        }
        cx.notify();
    }

    /// Full Search editor surface rendered as the editor-area global tab.
    pub(crate) fn render_search_editor(&mut self, cx: &mut Context<Self>) -> Div {
        let Some(editor) = self.search_editor.as_ref() else {
            return div().class("search-editor-page");
        };
        let focused = self.focus == FocusArea::SearchEditor;
        let focus_field = editor.focus_field;
        let query = editor.query.clone();
        let include = editor.include.clone();
        let exclude = editor.exclude.clone();
        let case_on = editor.case_sensitive;
        let word_on = editor.whole_word;
        let regex_on = editor.regex;
        let running = editor.running;
        let searched = editor.searched;
        let error = editor.error.clone();
        let results_len = editor.results.len();
        let has_query = !query.trim().is_empty();

        let query_class = if focused && focus_field == SearchEditorField::Query {
            "search-box search-editor-query-box focus"
        } else {
            "search-box search-editor-query-box"
        };
        let mut query_input = span().class(if query.is_empty() {
            "search-input placeholder"
        } else {
            "search-input"
        });
        if query.is_empty() {
            query_input = query_input.child("Search");
        } else {
            query_input = query_input.child(query.clone());
        }
        if focused && focus_field == SearchEditorField::Query {
            query_input = query_input.child(span().class("caret").child(""));
        }
        let query_box = div()
            .id("search-editor-query-box")
            .class(query_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::SearchEditor;
                    if let Some(editor) = this.search_editor.as_mut() {
                        editor.focus_field = SearchEditorField::Query;
                    }
                    cx.notify();
                }),
            )
            .child(query_input);

        let options = div()
            .class("search-options search-editor-options")
            .child(
                div()
                    .id("search-editor-case")
                    .class(if case_on {
                        "search-option active"
                    } else {
                        "search-option"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(editor) = this.search_editor.as_mut() {
                            editor.case_sensitive = !editor.case_sensitive;
                        }
                        if this
                            .search_editor
                            .as_ref()
                            .is_some_and(|editor| !editor.query.trim().is_empty())
                        {
                            this.run_search_editor(cx);
                        }
                        cx.notify();
                    }))
                    .child("Aa"),
            )
            .child(
                div()
                    .id("search-editor-word")
                    .class(if word_on {
                        "search-option active"
                    } else {
                        "search-option"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(editor) = this.search_editor.as_mut() {
                            editor.whole_word = !editor.whole_word;
                        }
                        if this
                            .search_editor
                            .as_ref()
                            .is_some_and(|editor| !editor.query.trim().is_empty())
                        {
                            this.run_search_editor(cx);
                        }
                        cx.notify();
                    }))
                    .child("ab"),
            )
            .child(
                div()
                    .id("search-editor-regex")
                    .class(if regex_on {
                        "search-option active"
                    } else {
                        "search-option"
                    })
                    .title("Use Regular Expression")
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(editor) = this.search_editor.as_mut() {
                            editor.regex = !editor.regex;
                        }
                        if this
                            .search_editor
                            .as_ref()
                            .is_some_and(|editor| !editor.query.trim().is_empty())
                        {
                            this.run_search_editor(cx);
                        }
                        cx.notify();
                    }))
                    .child(".*"),
            );

        let include_class = if focused && focus_field == SearchEditorField::Include {
            "search-box search-filter-box search-editor-filter focus"
        } else {
            "search-box search-filter-box search-editor-filter"
        };
        let mut include_text = span().class(if include.is_empty() {
            "search-input placeholder"
        } else {
            "search-input"
        });
        if include.is_empty() {
            include_text = include_text.child("files to include");
        } else {
            include_text = include_text.child(include.clone());
        }
        if focused && focus_field == SearchEditorField::Include {
            include_text = include_text.child(span().class("caret").child(""));
        }
        let include_box = div()
            .id("search-editor-include-box")
            .class(include_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::SearchEditor;
                    if let Some(editor) = this.search_editor.as_mut() {
                        editor.focus_field = SearchEditorField::Include;
                    }
                    cx.notify();
                }),
            )
            .child(include_text);
        let exclude_class = if focused && focus_field == SearchEditorField::Exclude {
            "search-box search-filter-box search-editor-filter focus"
        } else {
            "search-box search-filter-box search-editor-filter"
        };
        let mut exclude_text = span().class(if exclude.is_empty() {
            "search-input placeholder"
        } else {
            "search-input"
        });
        if exclude.is_empty() {
            exclude_text = exclude_text.child("files to exclude");
        } else {
            exclude_text = exclude_text.child(exclude.clone());
        }
        if focused && focus_field == SearchEditorField::Exclude {
            exclude_text = exclude_text.child(span().class("caret").child(""));
        }
        let exclude_box = div()
            .id("search-editor-exclude-box")
            .class(exclude_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::SearchEditor;
                    if let Some(editor) = this.search_editor.as_mut() {
                        editor.focus_field = SearchEditorField::Exclude;
                    }
                    cx.notify();
                }),
            )
            .child(exclude_text);
        let filters = div()
            .class("search-filter-row search-editor-filters")
            .child(include_box)
            .child(exclude_box);

        let toolbar = div()
            .class("search-editor-toolbar")
            .child(div().class("search-editor-title").child("Search"))
            .child(
                div()
                    .id("search-editor-refresh")
                    .class("diff-btn")
                    .title("Refresh Search Results")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.refresh_search_editor(cx);
                    }))
                    .child(icons::icon(icons::REFRESH)),
            )
            .child(
                div()
                    .id("search-editor-clear")
                    .class("diff-btn")
                    .title("Clear Search Results")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.clear_search_editor(cx);
                    }))
                    .child(icons::icon(icons::CLEAR_ALL)),
            )
            .child(
                div()
                    .id("search-editor-close")
                    .class("diff-btn")
                    .title("Close Search Editor")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_search_editor(cx);
                    }))
                    .child(icons::icon(icons::CLOSE)),
            );

        let mut body = div()
            .id("search-editor-results")
            .class("search-editor-results");
        if running {
            body = body.child(div().class("search-editor-empty").child("Searching..."));
        } else if let Some(error) = error {
            body = body.child(
                div()
                    .id("search-editor-error")
                    .class("search-editor-empty search-error")
                    .child(error),
            );
        } else if !searched || !has_query {
            body = body.child(
                div()
                    .class("search-editor-empty")
                    .child("Type to search across the workspace (live results)."),
            );
        } else if results_len == 0 {
            body = body.child(
                div()
                    .class("search-editor-empty")
                    .child(format!("No results found for '{}'.", query)),
            );
        } else {
            body = body.child(div().class("search-meta").child(format!(
                "{results_len}{} results",
                if results_len >= 300 { "+" } else { "" }
            )));
            let results = &self.search_editor.as_ref().unwrap().results;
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
                    let line = results[i].line;
                    let preview = results[i].preview.clone();
                    let hit_id = format!("search-editor-hit-{i}");
                    body = body.child(
                        div()
                            .id(hit_id)
                            .class("search-hit search-editor-hit")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_search_editor_hit(i);
                                cx.notify();
                            }))
                            .child(span().class("hit-line").child(format!("{}", line + 1)))
                            .child(span().class("hit-text").child(preview)),
                    );
                    i += 1;
                }
            }
        }

        div()
            .id("search-editor-page")
            .class("search-editor-page")
            .child(toolbar)
            .child(
                div()
                    .class("search-editor-form")
                    .child(query_box)
                    .child(options)
                    .child(filters),
            )
            .child(body)
    }
}
