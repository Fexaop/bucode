//! Explorer footer views: the active document's Outline and the active file's
//! Timeline. Both are line/file oriented fallbacks that keep the Explorer
//! useful without a language server or a full Git graph.

use std::path::PathBuf;
use std::thread;

use blenderui::prelude::*;

use crate::model::document::Position;
use crate::model::git::{self, GitFileCommit};
use crate::model::outline::{
    MAX_OUTLINE_SCAN_LINES, OutlineSymbol, outline_symbols_from_lines,
};
use crate::model::syntax::Language;

use super::icons;
use super::{FocusArea, LINE_H, Workbench};

/// Upper bound on outline rows rendered in one frame; the model already caps
/// extraction at 2000 symbols, and the footer is not virtualized.
const MAX_OUTLINE_ROWS: usize = 200;
/// Upper bound on timeline rows rendered in one frame.
const MAX_TIMELINE_ROWS: usize = 100;
/// Number of commits requested from git per file.
const TIMELINE_COMMIT_LIMIT: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OutlineKey {
    path: Option<PathBuf>,
    version: u64,
    language: Language,
}

pub(super) struct OutlineCache {
    key: OutlineKey,
    symbols: Vec<OutlineSymbol>,
}

#[derive(Default)]
pub(super) struct TimelineState {
    /// Workspace root, active file path, and git generation the entries
    /// belong to. A mismatch triggers a refresh when the view is expanded.
    key: Option<(PathBuf, PathBuf, u64)>,
    root: Option<PathBuf>,
    entries: Vec<GitFileCommit>,
    loading: bool,
    loaded: bool,
    error: Option<String>,
    generation: u64,
    diff_generation: u64,
}

impl Workbench {
    pub(super) fn render_explorer_footer_sections(&mut self, cx: &mut Context<Self>) -> Div {
        let mut container = div().class("sidebar-footer-sections");

        let outline_chev = if self.outline_expanded {
            icons::CHEVRON_DOWN
        } else {
            icons::CHEVRON_RIGHT
        };
        let outline_header = div()
            .id("explorer-outline")
            .class(if self.outline_expanded {
                "section-header"
            } else {
                "section-header collapsed"
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.outline_expanded = !this.outline_expanded;
                cx.notify();
            }))
            .child(div().class("chevron").child(icons::icon(outline_chev)))
            .child("Outline");
        container = container.child(outline_header);
        if self.outline_expanded {
            container = container.child(self.render_outline_rows(cx));
        }

        let timeline_chev = if self.timeline_expanded {
            icons::CHEVRON_DOWN
        } else {
            icons::CHEVRON_RIGHT
        };
        let timeline_header = div()
            .id("explorer-timeline")
            .class(if self.timeline_expanded {
                "section-header"
            } else {
                "section-header collapsed"
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.timeline_expanded = !this.timeline_expanded;
                if this.timeline_expanded {
                    this.refresh_timeline_if_needed(cx);
                }
                cx.notify();
            }))
            .child(div().class("chevron").child(icons::icon(timeline_chev)))
            .child("Timeline");
        container = container.child(timeline_header);
        if self.timeline_expanded {
            self.refresh_timeline_if_needed(cx);
            container = container.child(self.render_timeline_rows(cx));
        }
        container
    }

    fn render_outline_rows(&mut self, cx: &mut Context<Self>) -> Div {
        self.ensure_outline_cache();
        let mut list = div().id("outline-list").class("outline-list");
        let Some(cache) = self.outline_cache.as_ref() else {
            return list.child(
                div()
                    .id("outline-empty")
                    .class("outline-empty")
                    .child("No active file"),
            );
        };
        if cache.symbols.is_empty() {
            return list.child(
                div()
                    .id("outline-empty")
                    .class("outline-empty")
                    .child("No symbols found in this document."),
            );
        }
        let symbols: Vec<OutlineSymbol> = cache
            .symbols
            .iter()
            .take(MAX_OUTLINE_ROWS)
            .cloned()
            .collect();
        for (idx, sym) in symbols.into_iter().enumerate() {
            let line = sym.line;
            let column = sym.column;
            let indent = 12.0 + sym.depth.min(24) as f32 * 10.0;
            let mut row = div()
                .id(format!("outline-row-{idx}"))
                .class("tree-row outline-row")
                .pl(px(indent))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.outline_jump(line, column, cx);
                }))
                .child(
                    span()
                        .class("outline-glyph")
                        .child(sym.kind.glyph().to_string()),
                )
                .child(span().class("outline-name").child(sym.name.clone()));
            if !sym.detail.is_empty() {
                row = row.child(span().class("outline-detail").child(sym.detail.clone()));
            }
            list = list.child(row);
        }
        if let Some(cache) = self.outline_cache.as_ref() {
            if cache.symbols.len() > MAX_OUTLINE_ROWS {
                list = list.child(
                    div()
                        .id("outline-more")
                        .class("outline-empty")
                        .child(format!(
                            "… {} more symbols",
                            cache.symbols.len() - MAX_OUTLINE_ROWS
                        )),
                );
            }
        }
        list
    }

    fn render_timeline_rows(&mut self, cx: &mut Context<Self>) -> Div {
        let mut list = div().id("timeline-list").class("timeline-list");
        if self.timeline.loading && !self.timeline.loaded {
            return list.child(
                div()
                    .id("timeline-empty")
                    .class("outline-empty")
                    .child("Loading timeline…"),
            );
        }
        if let Some(error) = &self.timeline.error {
            return list.child(
                div()
                    .id("timeline-empty")
                    .class("outline-empty")
                    .child(error.clone()),
            );
        }
        let Some((_, path, _)) = self.timeline.key.as_ref() else {
            return list.child(
                div()
                    .id("timeline-empty")
                    .class("outline-empty")
                    .child("No active file"),
            );
        };
        if self.timeline.entries.is_empty() {
            return list.child(
                div()
                    .id("timeline-empty")
                    .class("outline-empty")
                    .child("No commits in this file's history."),
            );
        }
        let root = self.timeline.root.clone().unwrap_or_default();
        let path = path.clone();
        let entries: Vec<GitFileCommit> = self
            .timeline
            .entries
            .iter()
            .take(MAX_TIMELINE_ROWS)
            .cloned()
            .collect();
        for (idx, commit) in entries.into_iter().enumerate() {
            let root = root.clone();
            let path = path.clone();
            let hash = commit.hash.clone();
            let subject = commit.subject.clone();
            let meta = if commit.date.is_empty() {
                format!("{} · {}", commit.short_hash, commit.author)
            } else {
                format!("{} · {} · {}", commit.short_hash, commit.date, commit.author)
            };
            let row = div()
                .id(format!("timeline-row-{idx}"))
                .class("timeline-row")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_timeline_commit(root.clone(), path.clone(), hash.clone(), cx);
                }))
                .child(div().class("timeline-subject").child(subject))
                .child(div().class("timeline-meta").child(meta));
            list = list.child(row);
        }
        if self.timeline.entries.len() > MAX_TIMELINE_ROWS {
            list = list.child(
                div()
                    .id("timeline-more")
                    .class("outline-empty")
                    .child(format!(
                        "… {} more commits",
                        self.timeline.entries.len() - MAX_TIMELINE_ROWS
                    )),
            );
        }
        list
    }

    fn ensure_outline_cache(&mut self) {
        let computed = {
            let Some(open) = self.active_doc() else {
                self.outline_cache = None;
                return;
            };
            let key = OutlineKey {
                path: open.doc.path.clone(),
                version: open.doc.version,
                language: open.doc.language,
            };
            if self.outline_cache.as_ref().is_some_and(|c| c.key == key) {
                return;
            }
            let scan_lines = open.doc.line_count().min(MAX_OUTLINE_SCAN_LINES);
            let lines = (0..scan_lines).map(|i| open.doc.line(i));
            let symbols = outline_symbols_from_lines(open.doc.language, lines);
            (key, symbols)
        };
        self.outline_cache = Some(OutlineCache {
            key: computed.0,
            symbols: computed.1,
        });
    }

    pub(super) fn outline_jump(&mut self, line: usize, column: usize, cx: &mut Context<Self>) {
        let Some(idx) = self.active else {
            return;
        };
        if idx >= self.docs.len() {
            return;
        }
        let line_count = self.docs[idx].doc.line_count();
        let line = line.min(line_count.saturating_sub(1));
        let line_text = self.docs[idx].doc.line(line).into_owned();
        let col = column.min(line_text.chars().count());
        self.docs[idx].doc.set_cursor(Position::new(line, col), false);
        self.docs[idx].clear_multi_cursors();
        self.docs[idx].scroll_y = (line as f32 * LINE_H - self.geom.vp_h * 0.35).max(0.0);
        self.clamp_scroll();
        self.ensure_cursor_visible();
        self.focus = FocusArea::Editor;
        self.sync_navigation_location(super::navigation::NavReason::Navigation);
        cx.notify();
    }

    fn refresh_timeline_if_needed(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.root.clone() else {
            self.clear_timeline();
            return;
        };
        let Some(path) = self
            .active_doc()
            .and_then(|open| open.doc.path.clone())
            .filter(|path| path.is_absolute())
        else {
            self.clear_timeline();
            return;
        };
        let key = (root, path, self.git_generation);
        if self.timeline.key.as_ref() == Some(&key)
            && (self.timeline.loading || self.timeline.loaded)
        {
            return;
        }
        self.start_timeline_refresh(key, cx);
    }

    fn clear_timeline(&mut self) {
        if self.timeline.key.is_some() || !self.timeline.entries.is_empty() {
            self.timeline.generation = self.timeline.generation.wrapping_add(1);
        }
        self.timeline.key = None;
        self.timeline.root = None;
        self.timeline.entries.clear();
        self.timeline.loading = false;
        self.timeline.loaded = false;
        self.timeline.error = None;
    }

    fn start_timeline_refresh(&mut self, key: (PathBuf, PathBuf, u64), cx: &mut Context<Self>) {
        let (root, path, _) = key.clone();
        self.timeline.generation = self.timeline.generation.wrapping_add(1);
        let generation = self.timeline.generation;
        self.timeline.key = Some(key);
        self.timeline.root = Some(root.clone());
        self.timeline.entries.clear();
        self.timeline.loading = true;
        self.timeline.loaded = false;
        self.timeline.error = None;
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let _ = thread::Builder::new()
            .name("bucode-timeline".into())
            .spawn(move || {
                let result = git::file_history(&root, &path, TIMELINE_COMMIT_LIMIT);
                let expected_root = root.clone();
                let expected_path = path.clone();
                let _ = sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        if wb.timeline.generation != generation {
                            return;
                        }
                        let matches = wb.timeline.key.as_ref().is_some_and(|(r, p, _)| {
                            r.as_path() == expected_root.as_path()
                                && p.as_path() == expected_path.as_path()
                        });
                        if !matches {
                            return;
                        }
                        wb.timeline.loading = false;
                        wb.timeline.loaded = true;
                        match result {
                            Ok(entries) => {
                                wb.timeline.entries = entries;
                                wb.timeline.error = None;
                            }
                            Err(err) => {
                                wb.timeline.entries.clear();
                                wb.timeline.error = Some(err);
                            }
                        }
                        cx.notify();
                    });
                });
            });
    }

    fn open_timeline_commit(
        &mut self,
        root: PathBuf,
        path: PathBuf,
        hash: String,
        cx: &mut Context<Self>,
    ) {
        let Some(commit) = self
            .timeline
            .entries
            .iter()
            .find(|entry| entry.hash == hash)
            .cloned()
        else {
            return;
        };
        self.timeline.diff_generation = self.timeline.diff_generation.wrapping_add(1);
        let diff_generation = self.timeline.diff_generation;
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let _ = thread::Builder::new()
            .name("bucode-timeline-diff".into())
            .spawn(move || {
                let result = (|| -> Result<(String, String), String> {
                    let left = if commit.parent.is_empty() {
                        String::new()
                    } else {
                        match git::file_at_revision(&root, &path, &commit.parent) {
                            Ok(text) => text,
                            Err(err) if missing_revision_path(&err) => String::new(),
                            Err(err) => return Err(err),
                        }
                    };
                    let right = std::fs::read_to_string(&path)
                        .map_err(|err| format!("Cannot read {}: {err}", path.display()))?;
                    Ok((left, right))
                })();
                let expected_root = root.clone();
                let _ = sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        if wb.timeline.diff_generation != diff_generation {
                            return;
                        }
                        if wb.workspace.root.as_deref() != Some(expected_root.as_path()) {
                            return;
                        }
                        match result {
                            Ok((left, right)) => {
                                let name = path
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| path.display().to_string());
                                let left_label = format!(
                                    "{} ({}, {})",
                                    name, commit.short_hash, commit.date
                                );
                                wb.open_diff_texts(
                                    left_label,
                                    left,
                                    None,
                                    name,
                                    right,
                                    Some(path.clone()),
                                    cx,
                                );
                            }
                            Err(err) => {
                                wb.status_message = Some(format!("Timeline: {err}"));
                                cx.notify();
                            }
                        }
                    });
                });
            });
    }
}

/// `git show rev:path` fails when the path did not exist at that revision
/// (for example the commit that added the file). Treat that as an empty old
/// side instead of surfacing an error.
fn missing_revision_path(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("does not exist")
        || lower.contains("exists on disk, but not in")
        || (lower.contains("path ") && (lower.contains("not found") || lower.contains("not in")))
}
