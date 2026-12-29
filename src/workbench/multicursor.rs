//! Multi-cursor selection commands (VS Code's Add/Move Selection Find Match
//! actions, Select All Occurrences of Find Match, and Add Cursors to Line
//! Ends).
//!
//! Ctrl+D seeds the word under an empty cursor on the first press, then adds
//! the next case-insensitive occurrence and wraps around the document. The
//! previous-find-match and move-last-selection variants use the same search
//! semantics in the opposite/cyclic direction. Ctrl+Shift+L selects every
//! case-insensitive occurrence of the current selection in one step.
//! Shift+Alt+I turns each non-empty selection into a cursor on every line it
//! spans. All cap the cursor/selection count to avoid unbounded work.

use crate::model::document::{FindMatch, Position, Selection};

use super::editor::finish_multi_cursors;
use super::{OpenDoc, Workbench};

const MAX_MULTI_SELECTIONS: usize = 2000;

#[derive(Clone, Copy)]
enum FindDirection {
    Next,
    Previous,
}

fn range_eq(a: (Position, Position), b: (Position, Position)) -> bool {
    a.0 == b.0 && a.1 == b.1
}

fn is_extra_selected(open: &OpenDoc, range: (Position, Position)) -> bool {
    open.extra_selections.iter().any(|selection| {
        selection
            .range()
            .is_some_and(|existing| range_eq(existing, range))
    })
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
    is_extra_selected(open, range)
}

/// Find the first non-blocked match after (or before) the primary range,
/// wrapping around the document. Returns the match range.
fn pick_unselected_match<F>(
    matches: &[FindMatch],
    primary_range: (Position, Position),
    direction: FindDirection,
    mut blocked: F,
) -> Option<(Position, Position)>
where
    F: FnMut((Position, Position)) -> bool,
{
    if matches.is_empty() {
        return None;
    }
    let count = matches.len();
    let next_start = matches.partition_point(|m| (m.start, m.end) <= primary_range);
    let previous_end = matches.partition_point(|m| (m.start, m.end) < primary_range);
    for offset in 0..count {
        let index = match direction {
            FindDirection::Next => (next_start + offset) % count,
            FindDirection::Previous => (previous_end + count - 1 - offset) % count,
        };
        let range = (matches[index].start, matches[index].end);
        if !blocked(range) {
            return Some(range);
        }
    }
    None
}

impl Workbench {
    fn add_selection_to_find_match(&mut self, direction: FindDirection) {
        let Some(open) = self.active_doc_mut() else {
            return;
        };
        if open.doc.selection.is_empty() {
            let cursor = open.doc.cursor();
            open.doc.select_word_at(cursor);
            open.clear_multi_cursors();
            // First press only selects the word under the cursor; subsequent
            // presses add a match.
            return;
        }
        let Some(primary_range) = open.doc.selection.range() else {
            return;
        };
        let query = open.doc.selected_text();
        // `find_all` is line-based; multi-line selections have no match.
        if query.is_empty() || query.contains('\n') {
            return;
        }
        if open.extra_selections.len() >= MAX_MULTI_SELECTIONS {
            return;
        }
        let matches = open.doc.find_all(&query, false, MAX_MULTI_SELECTIONS);
        let Some((next_start, next_end)) =
            pick_unselected_match(&matches, primary_range, direction, |range| {
                is_selected(open, range)
            })
        else {
            return;
        };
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

    fn move_selection_to_find_match(&mut self, direction: FindDirection) {
        let Some(open) = self.active_doc_mut() else {
            return;
        };
        if open.doc.selection.is_empty() {
            let cursor = open.doc.cursor();
            open.doc.select_word_at(cursor);
            return;
        }
        let Some(primary_range) = open.doc.selection.range() else {
            return;
        };
        let query = open.doc.selected_text();
        if query.is_empty() || query.contains('\n') {
            return;
        }
        let matches = open.doc.find_all(&query, false, MAX_MULTI_SELECTIONS);
        let Some((start, end)) =
            pick_unselected_match(&matches, primary_range, direction, |range| {
                range_eq(range, primary_range) || is_extra_selected(open, range)
            })
        else {
            return;
        };
        open.doc.set_selection(start, end);
    }

    /// VS Code `editor.action.addSelectionToNextFindMatch` (Ctrl+D).
    pub(crate) fn add_selection_to_next_find_match(&mut self) {
        self.add_selection_to_find_match(FindDirection::Next);
    }

    /// VS Code `editor.action.addSelectionToPreviousFindMatch`.
    pub(crate) fn add_selection_to_previous_find_match(&mut self) {
        self.add_selection_to_find_match(FindDirection::Previous);
    }

    /// VS Code `editor.action.moveSelectionToNextFindMatch` (Ctrl+K Ctrl+D):
    /// move only the last (primary) selection to the next match, keeping the
    /// earlier selections.
    pub(crate) fn move_selection_to_next_find_match(&mut self) {
        self.move_selection_to_find_match(FindDirection::Next);
    }

    /// VS Code `editor.action.moveSelectionToPreviousFindMatch`.
    pub(crate) fn move_selection_to_previous_find_match(&mut self) {
        self.move_selection_to_find_match(FindDirection::Previous);
    }

    fn focus_cursor(&mut self, delta: isize) {
        let Some(open) = self.active_doc_mut() else {
            return;
        };
        let primary = open.doc.selection;
        let mut states: Vec<Selection> = Vec::with_capacity(
            1 + open.extra_selections.len() + open.extra_cursors.len(),
        );
        states.push(primary);
        states.extend(open.extra_selections.iter().copied());
        states.extend(
            open.extra_cursors
                .iter()
                .map(|&pos| Selection::new(pos)),
        );
        if states.len() <= 1 {
            return;
        }
        states.sort_by_key(|selection| selection.normalized());
        let Some(index) = states.iter().position(|selection| *selection == primary) else {
            return;
        };
        let count = states.len();
        let target = (index as isize + delta).rem_euclid(count as isize) as usize;
        let chosen = states.remove(target);
        open.doc.set_selection(chosen.anchor, chosen.cursor);
        open.extra_selections.clear();
        open.extra_cursors.clear();
        let primary_now = open.doc.selection;
        for selection in states {
            if selection == primary_now {
                continue;
            }
            if selection.is_empty() {
                if !open.extra_cursors.contains(&selection.cursor) {
                    open.extra_cursors.push(selection.cursor);
                }
            } else if !open.extra_selections.contains(&selection) {
                open.extra_selections.push(selection);
            }
        }
    }

    /// VS Code `editor.action.focusNextCursor`: make the next cursor
    /// (in document order, wrapping around) the primary cursor.
    pub(crate) fn focus_next_cursor(&mut self) {
        self.focus_cursor(1);
    }

    /// VS Code `editor.action.focusPreviousCursor`: make the previous cursor
    /// (in document order, wrapping around) the primary cursor.
    pub(crate) fn focus_previous_cursor(&mut self) {
        self.focus_cursor(-1);
    }

    /// VS Code `editor.action.insertCursorAbove` / `insertCursorBelow`
    /// (legacy ids `editor.add_cursor_above` / `below`): keep every existing
    /// cursor and selection and add a translated copy one line up
    /// (`delta < 0`) or down (`delta > 0`). Each translated endpoint shifts
    /// one line preserving selection direction, columns clamp to the target
    /// line length, and the multi-cursor cap is respected.
    pub fn add_cursor_vertical(&mut self, delta: isize) {
        if delta == 0 {
            return;
        }
        let Some(open) = self.active_doc_mut() else {
            return;
        };
        let line_count = open.doc.line_count();
        if line_count == 0 {
            return;
        }
        let step: isize = if delta < 0 { -1 } else { 1 };
        let max_line = line_count - 1;

        // Gather existing states (primary first) without duplicates.
        let mut existing: Vec<Selection> = Vec::with_capacity(
            1 + open.extra_selections.len() + open.extra_cursors.len(),
        );
        existing.push(open.doc.selection);
        for selection in open.extra_selections.iter().copied() {
            if !existing.contains(&selection) {
                existing.push(selection);
            }
        }
        for &pos in &open.extra_cursors {
            let selection = Selection::new(pos);
            if !existing.contains(&selection) {
                existing.push(selection);
            }
        }
        if existing.len() >= MAX_MULTI_SELECTIONS {
            return;
        }

        let translate_pos = |pos: Position| -> Position {
            let line = (pos.line as isize + step).clamp(0, max_line as isize) as usize;
            let col = pos.col.min(open.doc.line_len(line));
            Position::new(line, col)
        };
        let translated: Vec<Selection> = existing
            .iter()
            .map(|state| {
                Selection::between(translate_pos(state.anchor), translate_pos(state.cursor))
            })
            .collect();

        let mut total = existing.len();
        for selection in translated {
            if total >= MAX_MULTI_SELECTIONS {
                break;
            }
            if existing.contains(&selection) {
                continue;
            }
            if selection.is_empty() {
                if open.extra_cursors.contains(&selection.cursor) {
                    continue;
                }
                open.extra_cursors.push(selection.cursor);
            } else if !open.extra_selections.contains(&selection) {
                open.extra_selections.push(selection);
            } else {
                continue;
            }
            existing.push(selection);
            total += 1;
        }
        open.extra_selections.sort_by_key(|s| {
            let (start, end) = s.normalized();
            (start, end, s.anchor, s.cursor)
        });
        open.extra_cursors.sort();
        self.ensure_cursor_visible();
    }

    fn add_cursors_to_lines(&mut self, upward: bool) {
        let Some(open) = self.active_doc_mut() else {
            return;
        };
        let (start, end) = open.doc.selection.normalized();
        let line = start.line;
        let start_col = start.col;
        let end_col = end.col;
        let line_count = open.doc.line_count();
        let mut extra_selections: Vec<Selection> = Vec::new();
        let mut extra_cursors: Vec<Position> = Vec::new();
        let mut added = 1usize;
        let push_line = |open: &OpenDoc,
                             target: usize,
                             extra_selections: &mut Vec<Selection>,
                             extra_cursors: &mut Vec<Position>| {
            let len = open.doc.line_len(target);
            let anchor = Position::new(target, start_col.min(len));
            let cursor = Position::new(target, end_col.min(len));
            if anchor == cursor {
                extra_cursors.push(anchor);
            } else {
                extra_selections.push(Selection::between(anchor, cursor));
            }
        };
        if upward {
            let mut target = line;
            while target > 0 && added < MAX_MULTI_SELECTIONS {
                target -= 1;
                push_line(open, target, &mut extra_selections, &mut extra_cursors);
                added += 1;
            }
        } else {
            let mut target = line + 1;
            while target < line_count && added < MAX_MULTI_SELECTIONS {
                push_line(open, target, &mut extra_selections, &mut extra_cursors);
                added += 1;
                target += 1;
            }
        }
        let len = open.doc.line_len(line);
        let anchor = Position::new(line, start_col.min(len));
        let cursor = Position::new(line, end_col.min(len));
        open.doc.set_selection(anchor, cursor);
        open.extra_selections = extra_selections;
        open.extra_cursors = extra_cursors;
    }

    /// VS Code `editor.action.addCursorsToBottom`: place the primary
    /// selection on the original start line and repeat its normalized columns
    /// on every line below, up to the multi-cursor cap.
    pub(crate) fn add_cursors_to_bottom(&mut self) {
        self.add_cursors_to_lines(false);
    }

    /// VS Code `editor.action.addCursorsToTop`: place the primary selection on
    /// the original start line and repeat its normalized columns on every line
    /// above, up to the multi-cursor cap.
    pub(crate) fn add_cursors_to_top(&mut self) {
        self.add_cursors_to_lines(true);
    }

    /// VS Code `editor.action.insertCursorAtEndOfEachLineSelected`
    /// (Shift+Alt+I): turn each non-empty selection into cursors at the end of
    /// every line it spans, plus the selection end on the final line when it
    /// is not at column 0. Empty selections contribute nothing, matching
    /// VS Code's `getCursorsForSelection`.
    pub(crate) fn insert_cursor_at_end_of_each_line_selected(&mut self) {
        let Some(open) = self.active_doc_mut() else {
            return;
        };
        let fallback = open.doc.cursor();
        let selections: Vec<(Selection, bool)> = std::iter::once((open.doc.selection, true))
            .chain(
                open.extra_selections
                    .iter()
                    .copied()
                    .map(|selection| (selection, false)),
            )
            .collect();
        let mut points: Vec<(Position, bool)> = Vec::with_capacity(selections.len());
        let mut has_primary = false;
        for (selection, is_primary) in selections {
            let (start, end) = selection.normalized();
            if start == end {
                continue;
            }
            let mut line_points = 0usize;
            for line in start.line..end.line {
                if points.len() >= MAX_MULTI_SELECTIONS {
                    break;
                }
                points.push((Position::new(line, open.doc.line_len(line)), false));
                line_points += 1;
            }
            if points.len() >= MAX_MULTI_SELECTIONS {
                break;
            }
            if end.col > 0 {
                points.push((end, is_primary));
                has_primary |= is_primary;
            } else if is_primary && line_points > 0 {
                if let Some(last) = points.last_mut() {
                    last.1 = true;
                    has_primary = true;
                }
            }
        }
        if points.is_empty() {
            return;
        }
        if !has_primary {
            if let Some(first) = points.first_mut() {
                first.1 = true;
            }
        }
        finish_multi_cursors(open, points, fallback);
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
