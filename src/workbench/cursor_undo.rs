//! Cursor Undo / Cursor Redo (VS Code's `CursorUndoRedoController`).
//!
//! Each open document keeps a bounded history of cursor/selection states.
//! Pure selection changes record the previous state; content edits clear both
//! stacks. Cursor undo/redo restores the exact primary and extra selections,
//! scroll offsets, and must not record the restored state as a new transition.

use crate::model::document::{Position, Selection};

use super::{OpenDoc, Workbench};

const MAX_CURSOR_UNDO: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CursorState {
    primary: Selection,
    extra_selections: Vec<Selection>,
    extra_cursors: Vec<Position>,
}

impl CursorState {
    pub(super) fn capture(open: &OpenDoc) -> Self {
        Self {
            primary: open.doc.selection,
            extra_selections: open.extra_selections.clone(),
            extra_cursors: open.extra_cursors.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct CursorStackElement {
    state: CursorState,
    scroll_x: f32,
    scroll_y: f32,
}

struct WorkbenchCursorCapture {
    doc_idx: usize,
    docs_len: usize,
    version: u64,
    state: CursorState,
    scroll_x: f32,
    scroll_y: f32,
}

impl OpenDoc {
    pub(super) fn clear_cursor_history(&mut self) {
        self.cursor_undo.clear();
        self.cursor_redo.clear();
        self.cursor_history_version = self.doc.version;
    }

    /// Record the transition from `before` to the current selection state.
    /// Content edits between capture and commit clear history instead of
    /// recording an intermediate selection.
    pub(super) fn commit_cursor_change(
        &mut self,
        before_version: u64,
        before: CursorState,
        scroll_x: f32,
        scroll_y: f32,
    ) {
        let current_version = self.doc.version;
        if self.cursor_history_version != before_version {
            // History belongs to an older content version. It is stale even
            // if no wrapper observed the edit that changed the version.
            self.cursor_undo.clear();
            self.cursor_redo.clear();
            self.cursor_history_version = before_version;
        }
        if current_version != before_version {
            self.cursor_undo.clear();
            self.cursor_redo.clear();
            self.cursor_history_version = current_version;
            return;
        }
        let current = CursorState::capture(self);
        if current == before {
            return;
        }
        if self
            .cursor_undo
            .last()
            .is_some_and(|entry| entry.state == before)
        {
            return;
        }
        self.cursor_undo.push(CursorStackElement {
            state: before,
            scroll_x,
            scroll_y,
        });
        if self.cursor_undo.len() > MAX_CURSOR_UNDO {
            self.cursor_undo.remove(0);
        }
        self.cursor_redo.clear();
    }

    fn apply_cursor_stack(&mut self, element: CursorStackElement) {
        self.doc
            .set_selection(element.state.primary.anchor, element.state.primary.cursor);
        self.extra_selections = element.state.extra_selections;
        self.extra_cursors = element.state.extra_cursors;
        self.scroll_x = element.scroll_x;
        self.scroll_y = element.scroll_y;
    }

    pub(super) fn cursor_undo(&mut self) -> bool {
        if self.cursor_history_version != self.doc.version {
            self.clear_cursor_history();
            return false;
        }
        let Some(element) = self.cursor_undo.pop() else {
            return false;
        };
        self.cursor_redo.push(CursorStackElement {
            state: CursorState::capture(self),
            scroll_x: self.scroll_x,
            scroll_y: self.scroll_y,
        });
        if self.cursor_redo.len() > MAX_CURSOR_UNDO {
            self.cursor_redo.remove(0);
        }
        self.apply_cursor_stack(element);
        true
    }

    pub(super) fn cursor_redo(&mut self) -> bool {
        if self.cursor_history_version != self.doc.version {
            self.clear_cursor_history();
            return false;
        }
        let Some(element) = self.cursor_redo.pop() else {
            return false;
        };
        self.cursor_undo.push(CursorStackElement {
            state: CursorState::capture(self),
            scroll_x: self.scroll_x,
            scroll_y: self.scroll_y,
        });
        if self.cursor_undo.len() > MAX_CURSOR_UNDO {
            self.cursor_undo.remove(0);
        }
        self.apply_cursor_stack(element);
        true
    }
}

impl Workbench {
    fn capture_cursor_history(&self) -> Option<WorkbenchCursorCapture> {
        let doc_idx = self.active?;
        let open = self.docs.get(doc_idx)?;
        Some(WorkbenchCursorCapture {
            doc_idx,
            docs_len: self.docs.len(),
            version: open.doc.version,
            state: CursorState::capture(open),
            scroll_x: open.scroll_x,
            scroll_y: open.scroll_y,
        })
    }

    fn commit_cursor_history(&mut self, capture: Option<WorkbenchCursorCapture>, epoch: u64) {
        // Cursor Undo/Redo intentionally changes selection without recording a
        // new transition, including through enclosing key/command wrappers.
        if self.cursor_history_epoch != epoch {
            return;
        }
        let Some(capture) = capture else {
            return;
        };
        if self.active != Some(capture.doc_idx) || self.docs.len() != capture.docs_len {
            return;
        }
        let Some(open) = self.docs.get_mut(capture.doc_idx) else {
            return;
        };
        open.commit_cursor_change(
            capture.version,
            capture.state,
            capture.scroll_x,
            capture.scroll_y,
        );
    }

    /// Run an input/command boundary while recording a pure cursor state
    /// transition. Nested boundaries are safe: a transition whose old state is
    /// already on the undo stack is not duplicated.
    pub(crate) fn with_cursor_history<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let capture = self.capture_cursor_history();
        let epoch = self.cursor_history_epoch;
        let result = f(self);
        self.commit_cursor_history(capture, epoch);
        result
    }
}
