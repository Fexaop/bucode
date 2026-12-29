//! Multi-cursor selection commands (VS Code's Add Selection to Next Find
//! Match and Select All Occurrences of Find Match).
//!
//! Ctrl+D seeds the word under an empty cursor on the first press, then adds
//! the next case-insensitive occurrence and wraps around the document.
//! Ctrl+Shift+L selects every case-insensitive occurrence of the current
//! selection in one step. Both cap the selection count to avoid unbounded work.

use crate::model::document::{Position, Selection};

use super::{OpenDoc, Workbench};

const MAX_MULTI_SELECTIONS: usize = 2000;

fn range_eq(a: (Position, Position), b: (Position, Position)) -> bool {
    a.0 == b.0 && a.1 == b.1
}

fn is_selected(open: &OpenDoc, range: (Position, Position)) -> bool {
    if open
        .doc
        .selection
        .range()
        .is_some_and(|primary| range_eq(primary, range))
    {
        return true;
    }
    open.extra_selections.iter().any(|selection| {
        selection
            .range()
            .is_some_and(|existing| range_eq(existing, range))
    })
}

impl Workbench {
    /// VS Code `editor.action.addSelectionToNextFindMatch` (Ctrl+D).
    pub(crate) fn add_selection_to_next_find_match(&mut self) {
        let Some(open) = self.active_doc_mut() else {
            return;
        };
        if open.doc.selection.is_empty() {
            let cursor = open.doc.cursor();
            open.doc.select_word_at(cursor);
            open.clear_multi_cursors();
            // First press only selects the word under the cursor; subsequent
            // presses add the next match.
            return;
        }
        let Some(primary_range) = open.doc.selection.range() else {
            return;
        };
        let query = open.doc.selected_text();
        // `find_all` is line-based; multi-line selections have no next match.
        if query.is_empty() || query.contains('\n') {
            return;
        }
        if open.extra_selections.len() >= MAX_MULTI_SELECTIONS {
            return;
        }
        let matches = open.doc.find_all(&query, false, MAX_MULTI_SELECTIONS);
        if matches.is_empty() {
            return;
        }
        let start = matches.partition_point(|m| (m.start, m.end) <= primary_range);
        let count = matches.len();
        let chosen = (0..count).find_map(|offset| {
            let index = (start + offset) % count;
            let range = (matches[index].start, matches[index].end);
            (!is_selected(open, range)).then_some(index)
        });
        let Some(index) = chosen else {
            return;
        };
        let next_start = matches[index].start;
        let next_end = matches[index].end;
        let previous = open.doc.selection;
        if previous.range() != Some((next_start, next_end))
            && !open
                .extra_selections
                .iter()
                .any(|s| s.range() == previous.range())
        {
            open.extra_selections.push(previous);
        }
        open.doc.set_selection(next_start, next_end);
    }

    /// VS Code `editor.action.selectHighlights` (Ctrl+Shift+L): select every
    /// occurrence of the current selection (or the word under the cursor).
    pub(crate) fn select_all_find_matches(&mut self) {
        let Some(open) = self.active_doc_mut() else {
            return;
        };
        if open.doc.selection.is_empty() {
            let cursor = open.doc.cursor();
            open.doc.select_word_at(cursor);
            if open.doc.selection.is_empty() {
                return;
            }
        }
        let Some(primary_range) = open.doc.selection.range() else {
            return;
        };
        let query = open.doc.selected_text();
        if query.is_empty() || query.contains('\n') {
            return;
        }
        let matches = open.doc.find_all(&query, false, MAX_MULTI_SELECTIONS);
        if matches.is_empty() {
            return;
        }
        let primary_index = matches
            .iter()
            .position(|m| (m.start, m.end) == primary_range)
            .unwrap_or(0);
        let primary_start = matches[primary_index].start;
        let primary_end = matches[primary_index].end;
        let mut extras: Vec<Selection> = Vec::with_capacity(matches.len().saturating_sub(1));
        for (index, m) in matches.iter().enumerate() {
            if index != primary_index {
                extras.push(Selection::between(m.start, m.end));
            }
        }
        open.doc.set_selection(primary_start, primary_end);
        open.extra_selections = extras;
        open.extra_cursors.clear();
    }
}
