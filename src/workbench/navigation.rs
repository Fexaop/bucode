//! VS Code-style Go Back / Go Forward navigation history.
//!
//! This mirrors upstream `EditorNavigationStack` with the global
//! `GoFilter.NONE` stack: a single bounded stack of editor locations, where
//! same-line selection changes replace the current stop (preserving forward
//! history) and larger moves or explicit navigation jumps add a new stop
//! (truncating forward history).

use std::path::Path;

use crate::model::document::Selection;

use super::{FocusArea, Workbench};
use super::extensions::canonical_path_key;

/// Maximum number of navigation stops, matching VS Code's 50-entry stack.
const MAX_STACK_SIZE: usize = 50;

/// `TEXT_EDITOR_SELECTION_THRESHOLD` from upstream `textEditor.ts`.
const LINE_PROXIMITY_THRESHOLD: usize = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum NavTarget {
    File(std::path::PathBuf),
    Untitled(String),
}

#[derive(Clone, Copy, Debug)]
pub(super) enum NavTargetRef<'a> {
    File(&'a Path),
    Untitled(&'a str),
}

impl NavTargetRef<'_> {
    fn to_owned_target(self) -> NavTarget {
        match self {
            NavTargetRef::File(path) => NavTarget::File(path.to_path_buf()),
            NavTargetRef::Untitled(name) => NavTarget::Untitled(name.to_string()),
        }
    }
}

impl NavTarget {
    fn matches_ref(&self, target: NavTargetRef<'_>) -> bool {
        match (self, target) {
            (NavTarget::File(path), NavTargetRef::File(other)) => path.as_path() == other,
            (NavTarget::Untitled(name), NavTargetRef::Untitled(other)) => name == other,
            _ => false,
        }
    }
}

/// Why a location change happened. Explicitly navigated jumps may add a new
/// history stop even when the selection moved fewer than 10 lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NavReason {
    Normal,
    Navigation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectionRelation {
    Identical,
    Similar,
    Different,
}

/// Compare two selections the same way upstream `TextEditorPaneSelection`
/// does: only the smaller of anchor/cursor line matters, and columns are
/// ignored.
fn selection_relation(a: Selection, b: Selection) -> SelectionRelation {
    let a_line = a.anchor.line.min(a.cursor.line);
    let b_line = b.anchor.line.min(b.cursor.line);
    if a_line == b_line {
        SelectionRelation::Identical
    } else if a_line.abs_diff(b_line) < LINE_PROXIMITY_THRESHOLD {
        SelectionRelation::Similar
    } else {
        SelectionRelation::Different
    }
}

fn justifies_new_entry_same_target(
    relation: SelectionRelation,
    reason: NavReason,
) -> bool {
    match relation {
        SelectionRelation::Identical => false,
        SelectionRelation::Similar => reason == NavReason::Navigation,
        SelectionRelation::Different => true,
    }
}

#[derive(Clone, Debug)]
pub(super) struct NavEntry {
    target: NavTarget,
    selection: Selection,
}

#[derive(Clone, Debug)]
struct NavCurrentState {
    target: NavTarget,
    selection: Selection,
}

/// Bounded navigation stack. Pure model: no UI or filesystem state except
/// path normalization during rename/delete migration.
#[derive(Clone, Debug, Default)]
pub(super) struct NavigationHistory {
    stack: Vec<NavEntry>,
    index: isize,
    navigating: bool,
    current_state: Option<NavCurrentState>,
}

impl NavigationHistory {
    pub(super) fn can_go_back(&self) -> bool {
        self.index > 0
    }

    pub(super) fn can_go_forward(&self) -> bool {
        self.stack.len() as isize > self.index + 1
    }

    fn current(&self) -> Option<&NavEntry> {
        if self.index < 0 {
            return None;
        }
        self.stack.get(self.index as usize)
    }

    fn should_replace_stack_entry(
        entry: &NavEntry,
        target: NavTargetRef<'_>,
        selection: Selection,
    ) -> bool {
        entry.target.matches_ref(target)
            && selection_relation(entry.selection, selection)
                == SelectionRelation::Identical
    }

    fn replace_current(&mut self, target: NavTargetRef<'_>, selection: Selection) {
        if self.index >= 0 {
            if let Some(entry) = self.stack.get_mut(self.index as usize) {
                if !entry.target.matches_ref(target) {
                    entry.target = target.to_owned_target();
                }
                entry.selection = selection;
                return;
            }
        }
        self.push_new(target, selection);
    }

    fn push_new(&mut self, target: NavTargetRef<'_>, selection: Selection) {
        let keep = (self.index + 1).max(0) as usize;
        self.stack.truncate(keep);
        self.stack.push(NavEntry {
            target: target.to_owned_target(),
            selection,
        });
        if self.stack.len() > MAX_STACK_SIZE {
            self.stack.remove(0);
        }
        self.index = self.stack.len() as isize - 1;
    }

    fn add_or_replace(
        &mut self,
        target: NavTargetRef<'_>,
        selection: Selection,
        force_replace: bool,
    ) {
        let replace = match self.current() {
            Some(entry) => {
                force_replace
                    || Self::should_replace_stack_entry(entry, target, selection)
            }
            None => false,
        };
        if replace {
            if force_replace {
                // Forced replace is used when the new state does not justify a
                // new history stop; it always updates the current stop and
                // keeps any forward entries intact.
                if self.index >= 0 {
                    if let Some(entry) = self.stack.get_mut(self.index as usize) {
                        if !entry.target.matches_ref(target) {
                            entry.target = target.to_owned_target();
                        }
                        entry.selection = selection;
                    } else {
                        self.push_new(target, selection);
                    }
                } else {
                    self.push_new(target, selection);
                }
            } else {
                self.replace_current(target, selection);
            }
        } else {
            self.push_new(target, selection);
        }
    }

    /// Record the active editor selection observed at a frame/command boundary.
    pub(super) fn sync(
        &mut self,
        target: NavTargetRef<'_>,
        selection: Selection,
        reason: NavReason,
    ) {
        if self.navigating {
            match &mut self.current_state {
                Some(state) if state.target.matches_ref(target) => {
                    state.selection = selection;
                }
                _ => {
                    self.current_state = Some(NavCurrentState {
                        target: target.to_owned_target(),
                        selection,
                    });
                }
            }
            return;
        }

        let Some(state) = self.current_state.as_ref() else {
            self.current_state = Some(NavCurrentState {
                target: target.to_owned_target(),
                selection,
            });
            self.add_or_replace(target, selection, false);
            return;
        };

        if state.target.matches_ref(target) {
            if state.selection == selection {
                return;
            }
            let relation = selection_relation(state.selection, selection);
            let justifies = justifies_new_entry_same_target(relation, reason);
            if let Some(state) = self.current_state.as_mut() {
                state.selection = selection;
            }
            if justifies {
                self.add_or_replace(target, selection, false);
            } else {
                self.replace_current(target, selection);
            }
            return;
        }

        // Different editor input always starts a new history stop.
        self.current_state = Some(NavCurrentState {
            target: target.to_owned_target(),
            selection,
        });
        self.add_or_replace(target, selection, false);
    }

    /// Forget the active selection state without clearing the history stack.
    pub(super) fn clear_active(&mut self) {
        self.current_state = None;
    }

    pub(super) fn clear(&mut self) {
        self.stack.clear();
        self.index = -1;
        self.navigating = false;
        self.current_state = None;
    }

    pub(super) fn back_entry(&self) -> Option<(usize, NavEntry)> {
        if !self.can_go_back() {
            return None;
        }
        let index = (self.index - 1) as usize;
        self.stack.get(index).cloned().map(|entry| (index, entry))
    }

    pub(super) fn forward_entry(&self) -> Option<(usize, NavEntry)> {
        if !self.can_go_forward() {
            return None;
        }
        let index = (self.index + 1) as usize;
        self.stack.get(index).cloned().map(|entry| (index, entry))
    }

    pub(super) fn begin_navigation(&mut self, index: usize) {
        if index < self.stack.len() {
            self.index = index as isize;
            self.navigating = true;
        }
    }

    pub(super) fn end_navigation(&mut self) {
        self.navigating = false;
    }

    fn flatten(&mut self) {
        let mut flattened: Vec<NavEntry> = Vec::with_capacity(self.stack.len());
        for entry in self.stack.drain(..) {
            let skip = flattened.last().is_some_and(|previous| {
                previous.target == entry.target
                    && selection_relation(previous.selection, entry.selection)
                        == SelectionRelation::Identical
            });
            if !skip {
                flattened.push(entry);
            }
        }
        self.stack = flattened;
        self.index = self.stack.len() as isize - 1;
    }

    fn remove_where<F: Fn(&NavTarget) -> bool>(&mut self, predicate: F) {
        let previous_len = self.stack.len();
        self.stack.retain(|entry| !predicate(&entry.target));
        let state_matches = self
            .current_state
            .as_ref()
            .is_some_and(|state| predicate(&state.target));
        if self.stack.len() == previous_len {
            if state_matches {
                self.current_state = None;
            }
            return;
        }
        self.flatten();
        self.current_state = None;
    }

    /// Remove entries for a disposed untitled editor. Mirrors upstream
    /// `EditorNavigationStack.remove`, including flattening adjacent identical
    /// stops and clearing forward history via the index reset.
    pub(super) fn remove_untitled(&mut self, name: &str) {
        self.remove_where(|target| {
            matches!(target, NavTarget::Untitled(untitled) if untitled == name)
        });
    }

    /// Remove all file entries at or below a deleted path.
    pub(super) fn remove_path_under(&mut self, path: &Path) {
        let key = canonical_path_key(path);
        self.remove_where(|target| match target {
            NavTarget::File(candidate) => {
                let candidate = canonical_path_key(candidate);
                candidate == key || candidate.starts_with(&key)
            }
            NavTarget::Untitled(_) => false,
        });
    }

    fn remap_path(target: &mut NavTarget, old_key: &Path, new_path: &Path) {
        let NavTarget::File(candidate) = target else {
            return;
        };
        let key = canonical_path_key(candidate);
        if key == old_key {
            *candidate = new_path.to_path_buf();
        } else if let Ok(relative) = key.strip_prefix(old_key) {
            *candidate = new_path.join(relative);
        }
    }

    /// Rebase file entries after a file or folder rename.
    pub(super) fn rename_path(&mut self, old: &Path, new: &Path) {
        let old_key = canonical_path_key(old);
        for entry in &mut self.stack {
            Self::remap_path(&mut entry.target, &old_key, new);
        }
        if let Some(state) = self.current_state.as_mut() {
            Self::remap_path(&mut state.target, &old_key, new);
        }
    }

    /// Track identity changes from Save As: both an untitled buffer and an
    /// existing file rewritten to the new path become the new file path.
    pub(super) fn remap_saved_as(
        &mut self,
        old_file: Option<&Path>,
        old_untitled: Option<&str>,
        new_path: &Path,
    ) {
        let old_key = old_file.map(canonical_path_key);
        let remap = |target: &mut NavTarget| match target {
            NavTarget::Untitled(name)
                if old_untitled.is_some_and(|old| old == name.as_str()) =>
            {
                *target = NavTarget::File(new_path.to_path_buf());
            }
            NavTarget::File(candidate) => {
                if old_key.as_ref().is_some_and(|old| {
                    canonical_path_key(candidate).as_path() == old.as_path()
                }) {
                    *candidate = new_path.to_path_buf();
                }
            }
            NavTarget::Untitled(_) => {}
        };
        for entry in &mut self.stack {
            remap(&mut entry.target);
        }
        if let Some(state) = self.current_state.as_mut() {
            remap(&mut state.target);
        }
    }
}

impl Workbench {
    pub(super) fn sync_navigation_location(&mut self, reason: NavReason) {
        let Some(idx) = self.active else {
            self.navigation.clear_active();
            return;
        };
        let Some(open) = self.docs.get(idx) else {
            self.navigation.clear_active();
            return;
        };
        // Deferred placeholders report a synthetic empty selection; the real
        // selection is captured once hydration installs the document.
        if open.restore_token.is_some() {
            return;
        }
        let selection = open.doc.selection;
        let target = match (open.doc.path.as_deref(), open.untitled.as_deref()) {
            (Some(path), _) => NavTargetRef::File(path),
            (None, Some(name)) => NavTargetRef::Untitled(name),
            (None, None) => {
                self.navigation.clear_active();
                return;
            }
        };
        self.navigation.sync(target, selection, reason);
    }

    pub(crate) fn go_back(&mut self) {
        self.sync_navigation_location(NavReason::Normal);
        let Some((index, entry)) = self.navigation.back_entry() else {
            return;
        };
        self.navigate_to_history_entry(index, entry);
    }

    pub(crate) fn go_forward(&mut self) {
        self.sync_navigation_location(NavReason::Normal);
        let Some((index, entry)) = self.navigation.forward_entry() else {
            return;
        };
        self.navigate_to_history_entry(index, entry);
    }

    fn navigate_to_history_entry(&mut self, index: usize, entry: NavEntry) {
        self.navigation.begin_navigation(index);
        let restored = self.restore_navigation_entry(&entry);
        if restored {
            // Update the current-state snapshot while the navigating guard is
            // still active so the next render does not append a duplicate.
            self.sync_navigation_location(NavReason::Normal);
            self.navigation.end_navigation();
            return;
        }
        self.navigation.end_navigation();
        self.navigation.remove_entry_target(&entry.target);
        self.status_message = Some(match &entry.target {
            NavTarget::File(path) => {
                format!("Cannot navigate to {}: file unavailable", path.display())
            }
            NavTarget::Untitled(name) => {
                format!("Cannot navigate to {name}: editor was closed")
            }
        });
    }

    fn restore_navigation_entry(&mut self, entry: &NavEntry) -> bool {
        match &entry.target {
            NavTarget::File(path) => {
                if !self.load_file_checked(path) {
                    return false;
                }
                let matches = self
                    .active_doc()
                    .and_then(|open| open.doc.path.as_deref())
                    .is_some_and(|active| {
                        canonical_path_key(active) == canonical_path_key(path)
                    });
                if !matches {
                    return false;
                }
            }
            NavTarget::Untitled(name) => {
                let Some(idx) = self.docs.iter().position(|open| {
                    open.doc.path.is_none()
                        && open.untitled.as_deref() == Some(name.as_str())
                }) else {
                    return false;
                };
                self.sync_navigation_location(NavReason::Normal);
                self.activate_doc_checked(idx);
                let matches = self
                    .active_doc()
                    .is_some_and(|open| {
                        open.doc.path.is_none()
                            && open.untitled.as_deref() == Some(name.as_str())
                    });
                if !matches {
                    return false;
                }
            }
        }
        let Some(idx) = self.active else {
            return false;
        };
        if let Some(open) = self.docs.get_mut(idx) {
            open.doc.set_selection(entry.selection.anchor, entry.selection.cursor);
            open.clear_multi_cursors();
        } else {
            return false;
        }
        self.reveal_navigation_selection(idx);
        self.focus = FocusArea::Editor;
        true
    }

    fn reveal_navigation_selection(&mut self, idx: usize) {
        if idx != self.active.unwrap_or(usize::MAX) {
            return;
        }
        self.refresh_active_wrap();
        let (_, _, _, vp_h) = self.editor_viewport();
        let vh = vp_h.max(super::LINE_H);
        let outside = self.docs.get(idx).is_some_and(|open| {
            let cursor = open.doc.cursor();
            let row = open
                .wrap
                .as_ref()
                .and_then(|wrap| wrap.row_of_position(cursor.line, cursor.col))
                .map(|(row, _)| row)
                .unwrap_or(cursor.line);
            let y = row as f32 * super::LINE_H;
            y < open.scroll_y || y + super::LINE_H > open.scroll_y + vh - 2.0
        });
        if outside {
            if let Some(open) = self.docs.get_mut(idx) {
                let cursor = open.doc.cursor();
                let row = open
                    .wrap
                    .as_ref()
                    .and_then(|wrap| wrap.row_of_position(cursor.line, cursor.col))
                    .map(|(row, _)| row)
                    .unwrap_or(cursor.line);
                let y = row as f32 * super::LINE_H;
                open.scroll_y = (y + super::LINE_H * 0.5 - vh * 0.5).max(0.0);
            }
        }
        self.ensure_cursor_visible();
        self.clamp_scroll();
    }
}

impl NavigationHistory {
    fn remove_entry_target(&mut self, target: &NavTarget) {
        self.remove_where(|candidate| candidate == target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::document::Position;
    use std::path::PathBuf;

    fn sel(line: usize, col: usize) -> Selection {
        Selection::new(Position::new(line, col))
    }

    fn file(name: &str) -> PathBuf {
        PathBuf::from(format!("/tmp/bucode-nav-{name}"))
    }

    fn file_ref(path: &Path) -> NavTargetRef<'_> {
        NavTargetRef::File(path)
    }

    #[test]
    fn selection_thresholds_match_vscode() {
        assert_eq!(
            selection_relation(sel(4, 20), sel(4, 0)),
            SelectionRelation::Identical
        );
        assert_eq!(
            selection_relation(sel(4, 0), sel(5, 0)),
            SelectionRelation::Similar
        );
        assert_eq!(
            selection_relation(sel(4, 0), sel(13, 0)),
            SelectionRelation::Similar
        );
        assert_eq!(
            selection_relation(sel(4, 0), sel(14, 0)),
            SelectionRelation::Different
        );
        // The smaller of anchor/cursor line is used for a selection range.
        let ranged = Selection::between(Position::new(30, 0), Position::new(2, 0));
        assert_eq!(
            selection_relation(ranged, sel(2, 40)),
            SelectionRelation::Identical
        );
    }

    #[test]
    fn same_line_changes_replace_current_and_keep_forward() {
        let mut nav = NavigationHistory::default();
        let a = file("a");
        let b = file("b");
        let c = file("c");
        nav.sync(file_ref(&a), sel(0, 0), NavReason::Normal);
        nav.sync(file_ref(&b), sel(0, 0), NavReason::Normal);
        nav.sync(file_ref(&c), sel(0, 0), NavReason::Normal);
        nav.begin_navigation(0);
        nav.end_navigation();
        nav.sync(file_ref(&a), sel(0, 0), NavReason::Normal);

        nav.sync(file_ref(&a), sel(0, 5), NavReason::Normal);
        assert_eq!(nav.stack.len(), 3);
        assert_eq!(nav.index, 0);
        assert_eq!(nav.stack[0].selection, sel(0, 5));
        assert!(nav.can_go_forward());
    }

    #[test]
    fn similar_moves_replace_unless_navigation_truncates_forward() {
        let mut nav = NavigationHistory::default();
        let a = file("a");
        let b = file("b");
        let c = file("c");
        nav.sync(file_ref(&a), sel(0, 0), NavReason::Normal);
        nav.sync(file_ref(&b), sel(0, 0), NavReason::Normal);
        nav.sync(file_ref(&c), sel(0, 0), NavReason::Normal);
        nav.begin_navigation(0);
        nav.end_navigation();
        nav.sync(file_ref(&a), sel(0, 0), NavReason::Normal);

        // Similar move with Normal reason replaces the current stop.
        nav.sync(file_ref(&a), sel(5, 0), NavReason::Normal);
        assert_eq!(nav.stack.len(), 3);
        assert_eq!(nav.stack[0].selection, sel(5, 0));
        assert!(nav.can_go_forward());

        // Similar move with Navigation reason adds a stop and drops forward.
        nav.sync(file_ref(&a), sel(8, 0), NavReason::Navigation);
        assert_eq!(nav.stack.len(), 2);
        assert_eq!(nav.index, 1);
        assert_eq!(nav.stack[1].selection, sel(8, 0));
        assert!(!nav.can_go_forward());

        // Identical line navigation replaces the current stop.
        nav.sync(file_ref(&a), sel(8, 9), NavReason::Navigation);
        assert_eq!(nav.stack.len(), 2);
        assert_eq!(nav.stack[1].selection, sel(8, 9));
    }

    #[test]
    fn far_moves_add_and_truncate_forward_history() {
        let mut nav = NavigationHistory::default();
        let a = file("a");
        let b = file("b");
        let c = file("c");
        nav.sync(file_ref(&a), sel(0, 0), NavReason::Normal);
        nav.sync(file_ref(&b), sel(0, 0), NavReason::Normal);
        nav.sync(file_ref(&c), sel(0, 0), NavReason::Normal);
        nav.begin_navigation(0);
        nav.end_navigation();
        nav.sync(file_ref(&a), sel(0, 0), NavReason::Normal);

        nav.sync(file_ref(&a), sel(20, 0), NavReason::Normal);
        assert_eq!(nav.stack.len(), 2);
        assert_eq!(nav.index, 1);
        assert_eq!(nav.stack[1].selection, sel(20, 0));
        assert!(!nav.can_go_forward());
    }

    #[test]
    fn navigation_updates_current_state_without_adding_while_guarded() {
        let mut nav = NavigationHistory::default();
        let a = file("a");
        let b = file("b");
        nav.sync(file_ref(&a), sel(0, 0), NavReason::Normal);
        nav.sync(file_ref(&b), sel(0, 0), NavReason::Normal);
        assert_eq!(nav.stack.len(), 2);
        nav.begin_navigation(0);
        nav.sync(file_ref(&a), sel(0, 0), NavReason::Normal);
        assert_eq!(nav.stack.len(), 2);
        nav.end_navigation();
        nav.sync(file_ref(&a), sel(42, 0), NavReason::Normal);
        // The guarded sync updated the current state to a@0, so the far move
        // after navigation adds a new stop and truncates forward history.
        assert_eq!(nav.stack.len(), 2);
        assert_eq!(nav.index, 1);
        assert_eq!(nav.stack[0].selection, sel(0, 0));
        assert_eq!(nav.stack[1].selection, sel(42, 0));
        assert!(!nav.can_go_forward());
    }

    #[test]
    fn stack_is_bounded_to_fifty_entries() {
        let mut nav = NavigationHistory::default();
        let files: Vec<PathBuf> = (0..60).map(|i| file(&format!("f{i}"))).collect();
        for path in &files {
            nav.sync(file_ref(path), sel(0, 0), NavReason::Normal);
        }
        assert_eq!(nav.stack.len(), MAX_STACK_SIZE);
        assert_eq!(nav.index as usize, MAX_STACK_SIZE - 1);
        assert_eq!(nav.stack[0].target, NavTarget::File(files[10].clone()));
        assert_eq!(
            nav.stack[MAX_STACK_SIZE - 1].target,
            NavTarget::File(files[59].clone())
        );
    }

    #[test]
    fn remove_flattens_adjacent_identical_stops_and_clears_forward() {
        let mut nav = NavigationHistory::default();
        let a = file("a");
        let b = file("b");
        let c = file("c");
        nav.sync(file_ref(&a), sel(0, 0), NavReason::Normal);
        nav.sync(file_ref(&b), sel(0, 0), NavReason::Normal);
        nav.sync(file_ref(&a), sel(0, 0), NavReason::Normal);
        nav.sync(file_ref(&c), sel(0, 0), NavReason::Normal);
        assert_eq!(nav.stack.len(), 4);

        // Removing b makes a/a adjacent; identical stops collapse and forward
        // history is reset to the new end.
        nav.remove_where(|target| target == &NavTarget::File(b.clone()));
        assert_eq!(
            nav.stack
                .iter()
                .map(|entry| entry.target.clone())
                .collect::<Vec<_>>(),
            vec![NavTarget::File(a.clone()), NavTarget::File(c.clone())]
        );
        assert_eq!(nav.index, 1);
        assert!(!nav.can_go_forward());
        assert!(nav.can_go_back());
    }

    #[test]
    fn untitled_remove_and_save_as_remap() {
        let mut nav = NavigationHistory::default();
        let a = file("a");
        nav.sync(
            NavTargetRef::Untitled("Untitled-1"),
            sel(3, 0),
            NavReason::Normal,
        );
        nav.sync(file_ref(&a), sel(1, 0), NavReason::Normal);
        nav.sync(
            NavTargetRef::Untitled("Untitled-2"),
            sel(2, 0),
            NavReason::Normal,
        );

        nav.remap_saved_as(None, Some("Untitled-1"), &file("saved"));
        assert_eq!(nav.stack[0].target, NavTarget::File(file("saved")));

        nav.remove_untitled("Untitled-2");
        assert_eq!(nav.stack.len(), 2);
        assert_eq!(nav.stack[0].target, NavTarget::File(file("saved")));
        assert_eq!(nav.stack[1].target, NavTarget::File(a.clone()));
        assert_eq!(nav.index, 1);
        assert!(nav.stack.iter().all(|entry| {
            !matches!(&entry.target, NavTarget::Untitled(name) if name == "Untitled-2")
        }));
    }

    #[test]
    fn rename_and_delete_remap_file_targets() {
        let old = file("old");
        let nested = old.join("child");
        let new = file("new");
        let mut nav = NavigationHistory::default();
        nav.sync(file_ref(&old), sel(0, 0), NavReason::Normal);
        nav.sync(file_ref(&nested), sel(0, 0), NavReason::Normal);
        nav.rename_path(&old, &new);
        assert_eq!(nav.stack[0].target, NavTarget::File(new.clone()));
        assert_eq!(nav.stack[1].target, NavTarget::File(new.join("child")));

        nav.remove_path_under(&new);
        assert!(nav.stack.is_empty());
        assert_eq!(nav.index, -1);
        assert!(!nav.can_go_back());
        assert!(!nav.can_go_forward());
    }
}
