//! Explorer file-operation undo/redo.
//!
//! Mirrors VS Code's Explorer undo stack: create, rename/move, copy/paste,
//! and delete are recorded as bounded steps scoped to the open workspace.
//! Destructive steps park entries in a lazily-created temporary trash
//! directory so undo restores content without duplicating the workspace; the
//! trash is cleaned whenever steps are evicted, discarded, or the workspace
//! closes.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use blenderui::prelude::*;

use crate::model::settings::UndoConfirmLevel;
use crate::model::workspace::Workspace;

use super::{ConfirmAction, ConfirmState, FocusArea, Overlay, Workbench};

/// Matching VS Code's 50-entry Explorer undo stack.
const MAX_UNDO_STEPS: usize = 50;

static TRASH_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
enum ExplorerUndoOp {
    /// Created entry; undo moves it to a trash slot, redo restores it.
    Create { path: PathBuf, slot: String },
    /// Rename or move inside the workspace; undo moves `to -> from`.
    Rename { from: PathBuf, to: PathBuf },
    /// Deleted entry parked in a trash slot; undo restores it.
    Delete { original: PathBuf, slot: String },
    /// Copied destination; undo moves it to a trash slot, redo restores it.
    Copy { destination: PathBuf, slot: String },
}

impl ExplorerUndoOp {
    fn slot(&self) -> Option<&str> {
        match self {
            Self::Create { slot, .. }
            | Self::Delete { slot, .. }
            | Self::Copy { slot, .. } => Some(slot),
            Self::Rename { .. } => None,
        }
    }

    /// Source and destination paths for this op in the given direction.
    fn paths(&self, undo: bool, trash_root: &Path) -> (PathBuf, PathBuf) {
        match self {
            Self::Create { path, slot } => {
                let slot = trash_root.join(slot);
                if undo {
                    (path.clone(), slot)
                } else {
                    (slot, path.clone())
                }
            }
            Self::Rename { from, to } => {
                if undo {
                    (to.clone(), from.clone())
                } else {
                    (from.clone(), to.clone())
                }
            }
            Self::Delete { original, slot } => {
                let slot = trash_root.join(slot);
                if undo {
                    (slot, original.clone())
                } else {
                    (original.clone(), slot)
                }
            }
            Self::Copy { destination, slot } => {
                let slot = trash_root.join(slot);
                if undo {
                    (destination.clone(), slot)
                } else {
                    (slot, destination.clone())
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ExplorerUndoStep {
    pub(super) label: String,
    /// Computed at operation time like VS Code's `confirmBeforeUndo`.
    pub(super) confirm_before_undo: bool,
    ops: Vec<ExplorerUndoOp>,
}

#[derive(Default)]
pub(super) struct ExplorerUndoHistory {
    undo: Vec<ExplorerUndoStep>,
    redo: Vec<ExplorerUndoStep>,
    trash_root: Option<PathBuf>,
    next_slot: u64,
}

impl ExplorerUndoHistory {
    fn allocate_slot(&mut self) -> String {
        self.next_slot += 1;
        format!("slot-{}", self.next_slot)
    }

    fn ensure_trash_root(&mut self) -> std::io::Result<PathBuf> {
        if let Some(root) = self.trash_root.clone() {
            if root.is_dir() {
                return Ok(root);
            }
            if std::fs::create_dir(&root).is_ok() {
                set_private_dir(&root);
                return Ok(root);
            }
            self.trash_root = None;
        }
        let base = std::env::temp_dir();
        loop {
            let id = TRASH_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!(
                "bucode-explorer-undo-{}-{id}",
                std::process::id()
            ));
            match std::fs::create_dir(&candidate) {
                Ok(()) => {
                    set_private_dir(&candidate);
                    self.trash_root = Some(candidate.clone());
                    return Ok(candidate);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn cleanup_step(&self, step: &ExplorerUndoStep) {
        let Some(root) = self.trash_root.as_ref() else {
            return;
        };
        for op in &step.ops {
            if let Some(slot) = op.slot() {
                remove_path_any(&root.join(slot));
            }
        }
    }

    fn push(&mut self, step: ExplorerUndoStep) {
        let discarded: Vec<_> = self.redo.drain(..).collect();
        for old in discarded {
            self.cleanup_step(&old);
        }
        self.undo.push(step);
        if self.undo.len() > MAX_UNDO_STEPS {
            let excess = self.undo.len() - MAX_UNDO_STEPS;
            let evicted: Vec<_> = self.undo.drain(..excess).collect();
            for old in evicted {
                self.cleanup_step(&old);
            }
        }
    }

    pub(super) fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        if let Some(root) = self.trash_root.take() {
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

impl Drop for ExplorerUndoHistory {
    fn drop(&mut self) {
        self.clear();
    }
}

fn set_private_dir(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn remove_path_any(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => {
            let _ = std::fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = std::fs::remove_file(path);
        }
        Err(_) => {}
    }
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn preflight_op(
    op: &ExplorerUndoOp,
    undo: bool,
    trash_root: &Path,
) -> Result<(), String> {
    let (source, destination) = op.paths(undo, trash_root);
    if std::fs::symlink_metadata(&source).is_err() {
        return Err(format!("{} no longer exists", source.display()));
    }
    if std::fs::symlink_metadata(&destination).is_ok() {
        return Err(format!("{} already exists", destination.display()));
    }
    Ok(())
}

fn apply_op_paths(
    workspace: &Workspace,
    op: &ExplorerUndoOp,
    undo: bool,
    trash_root: &Path,
) -> std::io::Result<()> {
    let (source, destination) = op.paths(undo, trash_root);
    match op {
        ExplorerUndoOp::Rename { .. } => workspace
            .move_entry(&source, &destination)
            .map(|_| ()),
        _ if destination.starts_with(trash_root) => workspace
            .move_entry_out(&source, &destination)
            .map(|_| ()),
        _ => workspace
            .restore_entry_in(&source, &destination)
            .map(|_| ()),
    }
}

#[derive(Default)]
struct ExplorerApplyOutcome {
    /// Workspace-to-workspace path moves `(old, new)` for editor rebasing.
    moves: Vec<(PathBuf, PathBuf)>,
    /// Paths removed from the workspace (to trash).
    removed: Vec<PathBuf>,
    /// Selection targets to reveal after the operation.
    targets: Vec<PathBuf>,
}

impl Workbench {
    pub(super) fn clear_explorer_undo(&mut self) {
        self.explorer_undo.clear();
    }

    pub(super) fn record_explorer_create(&mut self, path: PathBuf) {
        let slot = self.explorer_undo.allocate_slot();
        self.explorer_undo.push(ExplorerUndoStep {
            label: format!("Create {}", name_of(&path)),
            confirm_before_undo: true,
            ops: vec![ExplorerUndoOp::Create { path, slot }],
        });
    }

    pub(super) fn record_explorer_rename(&mut self, from: PathBuf, to: PathBuf) {
        let label = format!("Rename {} to {}", name_of(&from), name_of(&to));
        let confirm_before_undo =
            self.settings.explorer_confirm_undo == UndoConfirmLevel::Verbose;
        self.explorer_undo.push(ExplorerUndoStep {
            label,
            confirm_before_undo,
            ops: vec![ExplorerUndoOp::Rename { from, to }],
        });
    }

    pub(super) fn record_explorer_transfer(
        &mut self,
        pairs: &[(PathBuf, PathBuf)],
        copy: bool,
    ) {
        if pairs.is_empty() {
            return;
        }
        let mut ops = Vec::with_capacity(pairs.len());
        for (source, destination) in pairs {
            if copy {
                let slot = self.explorer_undo.allocate_slot();
                ops.push(ExplorerUndoOp::Copy {
                    destination: destination.clone(),
                    slot,
                });
            } else {
                ops.push(ExplorerUndoOp::Rename {
                    from: source.clone(),
                    to: destination.clone(),
                });
            }
        }
        let label = if copy {
            if pairs.len() > 1 {
                format!("Paste {} files", pairs.len())
            } else {
                format!("Paste {}", name_of(&pairs[0].1))
            }
        } else if pairs.len() > 1 {
            format!("Move {} files", pairs.len())
        } else {
            format!("Move {}", name_of(&pairs[0].1))
        };
        let confirm_before_undo = if copy {
            self.settings.explorer_confirm_undo != UndoConfirmLevel::Light
        } else {
            self.settings.explorer_confirm_undo == UndoConfirmLevel::Verbose
        };
        self.explorer_undo.push(ExplorerUndoStep {
            label,
            confirm_before_undo,
            ops,
        });
    }

    /// Move a workspace entry into a fresh trash slot for an undoable delete.
    pub(super) fn move_explorer_entry_to_trash(
        &mut self,
        path: &Path,
    ) -> std::io::Result<String> {
        let slot = self.explorer_undo.allocate_slot();
        let root = self.explorer_undo.ensure_trash_root()?;
        self.workspace.move_entry_out(path, &root.join(&slot))?;
        Ok(slot)
    }

    pub(super) fn record_explorer_delete(&mut self, deleted: &[(PathBuf, String)]) {
        if deleted.is_empty() {
            return;
        }
        let ops = deleted
            .iter()
            .map(|(original, slot)| ExplorerUndoOp::Delete {
                original: original.clone(),
                slot: slot.clone(),
            })
            .collect();
        let label = if deleted.len() > 1 {
            format!("Delete {} files", deleted.len())
        } else {
            format!("Delete {}", name_of(&deleted[0].0))
        };
        self.explorer_undo.push(ExplorerUndoStep {
            label,
            confirm_before_undo: false,
            ops,
        });
    }

    /// Intercept `edit.undo` while the Explorer is focused. Returns false so
    /// the command falls back to editor undo when Explorer undo does not apply.
    pub(super) fn try_explorer_undo(&mut self, cx: &mut Context<Self>) -> bool {
        if self.focus != FocusArea::Explorer || !self.settings.explorer_enable_undo {
            return false;
        }
        let Some(step) = self.explorer_undo.undo.last() else {
            return false;
        };
        if step.confirm_before_undo {
            let label = step.label.clone();
            self.overlay = Overlay::Confirm(ConfirmState {
                message: format!("Would you like to undo '{label}'?"),
                action: ConfirmAction::ExplorerUndo,
            });
        } else {
            self.apply_explorer_undo(cx);
        }
        true
    }

    /// Intercept `edit.redo` while the Explorer is focused. Redo never
    /// prompts, matching VS Code.
    pub(super) fn try_explorer_redo(&mut self, cx: &mut Context<Self>) -> bool {
        if self.focus != FocusArea::Explorer
            || !self.settings.explorer_enable_undo
            || self.explorer_undo.redo.is_empty()
        {
            return false;
        }
        self.apply_explorer_redo(cx);
        true
    }

    pub(super) fn apply_explorer_undo(&mut self, cx: &mut Context<Self>) {
        let Some(step) = self.explorer_undo.undo.last().cloned() else {
            return;
        };
        match self.apply_explorer_step(&step, true) {
            Ok(outcome) => {
                self.explorer_undo.undo.pop();
                self.explorer_undo.redo.push(step.clone());
                self.finish_explorer_step(&step, outcome, true, cx);
            }
            Err(err) => {
                self.status_message =
                    Some(format!("Cannot undo '{}': {err}", step.label));
                self.focus = FocusArea::Explorer;
            }
        }
    }

    pub(super) fn apply_explorer_redo(&mut self, cx: &mut Context<Self>) {
        let Some(step) = self.explorer_undo.redo.last().cloned() else {
            return;
        };
        match self.apply_explorer_step(&step, false) {
            Ok(outcome) => {
                self.explorer_undo.redo.pop();
                self.explorer_undo.undo.push(step.clone());
                self.finish_explorer_step(&step, outcome, false, cx);
            }
            Err(err) => {
                self.status_message =
                    Some(format!("Cannot redo '{}': {err}", step.label));
                self.focus = FocusArea::Explorer;
            }
        }
    }

    fn apply_explorer_step(
        &mut self,
        step: &ExplorerUndoStep,
        undo: bool,
    ) -> Result<ExplorerApplyOutcome, String> {
        let needs_trash = step.ops.iter().any(|op| op.slot().is_some());
        let trash_root = if needs_trash {
            self.explorer_undo
                .ensure_trash_root()
                .map_err(|err| err.to_string())?
        } else {
            PathBuf::new()
        };
        let ordered: Vec<&ExplorerUndoOp> = if undo {
            step.ops.iter().rev().collect()
        } else {
            step.ops.iter().collect()
        };
        for op in &ordered {
            preflight_op(op, undo, &trash_root)?;
        }
        let mut applied: Vec<&ExplorerUndoOp> = Vec::with_capacity(ordered.len());
        for op in &ordered {
            if let Err(err) = apply_op_paths(&self.workspace, op, undo, &trash_root) {
                // Roll back already-applied moves in reverse order so a failed
                // bulk undo/redo never leaves a half-applied tree.
                for done in applied.iter().rev() {
                    let _ = apply_op_paths(&self.workspace, done, !undo, &trash_root);
                }
                return Err(err.to_string());
            }
            applied.push(op);
        }
        let mut outcome = ExplorerApplyOutcome::default();
        for op in &ordered {
            match (op, undo) {
                (ExplorerUndoOp::Create { path, .. }, true) => {
                    outcome.removed.push(path.clone());
                    if let Some(parent) = path.parent() {
                        outcome.targets.push(parent.to_path_buf());
                    }
                }
                (ExplorerUndoOp::Create { path, .. }, false) => {
                    outcome.targets.push(path.clone());
                }
                (ExplorerUndoOp::Rename { from, to }, true) => {
                    outcome.moves.push((to.clone(), from.clone()));
                    outcome.targets.push(from.clone());
                }
                (ExplorerUndoOp::Rename { from, to }, false) => {
                    outcome.moves.push((from.clone(), to.clone()));
                    outcome.targets.push(to.clone());
                }
                (ExplorerUndoOp::Delete { original, .. }, true) => {
                    outcome.targets.push(original.clone());
                }
                (ExplorerUndoOp::Delete { original, .. }, false) => {
                    outcome.removed.push(original.clone());
                    if let Some(parent) = original.parent() {
                        outcome.targets.push(parent.to_path_buf());
                    }
                }
                (ExplorerUndoOp::Copy { destination, .. }, true) => {
                    outcome.removed.push(destination.clone());
                    if let Some(parent) = destination.parent() {
                        outcome.targets.push(parent.to_path_buf());
                    }
                }
                (ExplorerUndoOp::Copy { destination, .. }, false) => {
                    outcome.targets.push(destination.clone());
                }
            }
        }
        Ok(outcome)
    }

    fn finish_explorer_step(
        &mut self,
        step: &ExplorerUndoStep,
        outcome: ExplorerApplyOutcome,
        undo: bool,
        cx: &mut Context<Self>,
    ) {
        for (old, new) in &outcome.moves {
            self.apply_explorer_move(old, new);
        }
        for path in &outcome.removed {
            self.close_open_docs_under_path(path);
            self.forget_closed_editors_under(path);
        }
        if !outcome.removed.is_empty() {
            if let Some(clipboard) = self.explorer_clipboard.as_mut() {
                clipboard.paths.retain(|path| {
                    !outcome
                        .removed
                        .iter()
                        .any(|removed| path == removed || path.starts_with(removed))
                });
                if clipboard.paths.is_empty() {
                    self.explorer_clipboard = None;
                }
            }
        }
        self.workspace.reload();
        let root = self.workspace.root.clone();
        let mut targets: Vec<PathBuf> = Vec::new();
        for path in outcome.targets {
            let path = path.canonicalize().unwrap_or(path);
            let inside = root
                .as_deref()
                .is_some_and(|root| path.starts_with(root));
            if inside && path.exists() && !targets.contains(&path) {
                targets.push(path);
            }
        }
        if targets.is_empty() {
            if let Some(root) = root {
                targets.push(root);
            }
        }
        for target in &targets {
            self.workspace.reveal(target);
        }
        if let Some(primary) = targets.first().cloned() {
            self.select_explorer_single(&primary);
            if targets.len() > 1 {
                self.explorer_selection = targets.clone();
                self.explorer_selection_anchor = targets.last().cloned();
            }
        }
        self.prune_explorer_selection_to_visible();
        self.focus = FocusArea::Explorer;
        self.status_message = Some(if undo {
            format!("Undid {}", step.label)
        } else {
            format!("Redid {}", step.label)
        });
        self.schedule_session_save();
        self.refresh_git(cx);
    }
}
