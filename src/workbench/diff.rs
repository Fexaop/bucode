//! Side-by-side/inline diff editor and three-way merge editor.
//!
//! The line diff and merge algorithms live in `crate::model::diff`; this
//! module owns the workbench state, commands and rendering surface.

use std::path::{Path, PathBuf};

use blenderui::prelude::*;

use crate::model::diff::{
    DiffCell, DiffRowKind, InlineSpan, LineDiff, MergeChoice, MergeDocument, MergeSegment,
    MergeSegmentKind,
};
use crate::model::git;

use super::icons;
use super::{FocusArea, LINE_H, Workbench};

/// Toggle between side-by-side and inline diff layouts.
const DIFF_TOOLBAR_H: f32 = 36.0;
const DIFF_HEADER_H: f32 = 24.0;
const MERGE_TOOLBAR_H: f32 = 36.0;
const MERGE_HEADER_H: f32 = 24.0;

/// Which Git partial-staging operation a diff editor is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitDiffMode {
    /// Index (left) vs working tree (right): stage or revert hunks.
    StageWorking,
    /// HEAD (left) vs index (right): unstage hunks.
    UnstageStaged,
}

/// Git context attached to a diff opened from the Source Control panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitDiffContext {
    pub repo_root: PathBuf,
    pub rel_path: PathBuf,
    pub mode: GitDiffMode,
    /// True when the left side has no blob (untracked or newly added file).
    pub old_is_null: bool,
}

/// State for a single diff editor tab.
#[derive(Clone, Debug)]
pub struct DiffEditorState {
    pub left_path: Option<PathBuf>,
    pub right_path: Option<PathBuf>,
    pub left_label: String,
    pub right_label: String,
    pub left_text: String,
    pub right_text: String,
    pub left_saved_text: String,
    pub right_saved_text: String,
    pub diff: LineDiff,
    pub active_hunk: usize,
    pub inline: bool,
    pub scroll_y: f32,
    /// Set when this diff was opened from Source Control for partial staging.
    pub git: Option<GitDiffContext>,
}

impl DiffEditorState {
    fn new(
        left_label: String,
        left_text: String,
        left_path: Option<PathBuf>,
        right_label: String,
        right_text: String,
        right_path: Option<PathBuf>,
    ) -> Self {
        let diff = LineDiff::from_texts(&left_text, &right_text);
        Self {
            left_path,
            right_path,
            left_label,
            right_label,
            left_saved_text: left_text.clone(),
            right_saved_text: right_text.clone(),
            left_text,
            right_text,
            diff,
            active_hunk: 0,
            inline: false,
            scroll_y: 0.0,
            git: None,
        }
    }

    pub fn left_dirty(&self) -> bool {
        self.left_text != self.left_saved_text
    }

    pub fn right_dirty(&self) -> bool {
        self.right_text != self.right_saved_text
    }

    fn rebuild(&mut self) {
        self.diff = LineDiff::from_texts(&self.left_text, &self.right_text);
        if self.diff.hunks.is_empty() {
            self.active_hunk = 0;
        } else {
            self.active_hunk = self.active_hunk.min(self.diff.hunks.len() - 1);
        }
        self.scroll_y = self.scroll_y.max(0.0);
    }

    fn active_hunk_range(&self) -> Option<std::ops::Range<usize>> {
        self.diff
            .hunks
            .get(self.active_hunk)
            .map(|hunk| hunk.row_range.clone())
    }
}

/// A flattened visual row of the merge editor. Each pane gets the line at the
/// same offset so conflicts line up horizontally across panes.
#[derive(Clone, Debug)]
struct MergeViewRow {
    conflict: Option<usize>,
    kind: MergeSegmentKind,
    current: Option<String>,
    base: Option<String>,
    incoming: Option<String>,
    result: Option<String>,
}

/// State for a single three-way merge editor tab.
#[derive(Clone, Debug)]
pub struct MergeEditorState {
    pub current_path: PathBuf,
    pub incoming_path: PathBuf,
    pub base_path: PathBuf,
    pub result_path: PathBuf,
    pub current_label: String,
    pub incoming_label: String,
    pub base_label: String,
    pub result_label: String,
    pub merge: MergeDocument,
    pub active_conflict: usize,
    pub show_base: bool,
    pub scroll_y: f32,
    layout: Vec<MergeViewRow>,
}

impl MergeEditorState {
    fn new(
        current_path: PathBuf,
        incoming_path: PathBuf,
        base_path: PathBuf,
        result_path: PathBuf,
        current_text: &str,
        incoming_text: &str,
        base_text: &str,
    ) -> Self {
        let merge = MergeDocument::new(base_text, current_text, incoming_text);
        let layout = merge_row_layout(&merge);
        Self {
            current_label: file_label(&current_path),
            incoming_label: file_label(&incoming_path),
            base_label: file_label(&base_path),
            result_label: file_label(&result_path),
            current_path,
            incoming_path,
            base_path,
            result_path,
            merge,
            active_conflict: 0,
            show_base: false,
            scroll_y: 0.0,
            layout,
        }
    }

    pub fn row_count(&self) -> usize {
        self.layout.len()
    }

    fn rebuild_layout(&mut self) {
        self.layout = merge_row_layout(&self.merge);
        if self.merge.conflict_count == 0 {
            self.active_conflict = 0;
        } else {
            self.active_conflict = self
                .active_conflict
                .min(self.merge.conflict_count.saturating_sub(1));
        }
    }
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn diff_lines_display(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    trimmed
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect()
}

/// Resolve one merge segment to the text it contributes to the result pane.
fn merge_segment_result_text(merge: &MergeDocument, segment: &MergeSegment) -> String {
    match segment.kind {
        MergeSegmentKind::Unchanged | MergeSegmentKind::Current => segment.current_text.clone(),
        MergeSegmentKind::Incoming => segment.incoming_text.clone(),
        MergeSegmentKind::Both => {
            if segment.current_text == segment.incoming_text {
                segment.current_text.clone()
            } else {
                let mut out = segment.current_text.clone();
                if !out.ends_with('\n') && !segment.incoming_text.is_empty() {
                    out.push('\n');
                }
                out.push_str(&segment.incoming_text);
                out
            }
        }
        MergeSegmentKind::Conflict => {
            let choice = segment
                .conflict_index
                .map(|idx| merge.choice(idx))
                .unwrap_or(MergeChoice::Unresolved);
            match choice {
                MergeChoice::Current => segment.current_text.clone(),
                MergeChoice::Incoming => segment.incoming_text.clone(),
                MergeChoice::Both => {
                    let mut out = segment.current_text.clone();
                    if !out.ends_with('\n') && !segment.incoming_text.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&segment.incoming_text);
                    out
                }
                MergeChoice::Base => segment.base_text.clone(),
                MergeChoice::Unresolved => {
                    let mut out = String::from("<<<<<<< current\n");
                    out.push_str(&segment.current_text);
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str("=======\n");
                    out.push_str(&segment.incoming_text);
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(">>>>>>> incoming\n");
                    out
                }
            }
        }
    }
}

fn merge_row_layout(merge: &MergeDocument) -> Vec<MergeViewRow> {
    let mut rows = Vec::new();
    for segment in &merge.segments {
        let current = diff_lines_display(&segment.current_text);
        let base = diff_lines_display(&segment.base_text);
        let incoming = diff_lines_display(&segment.incoming_text);
        let result_text = merge_segment_result_text(merge, segment);
        let result = diff_lines_display(&result_text);
        let height = current
            .len()
            .max(base.len())
            .max(incoming.len())
            .max(result.len())
            .max(1);
        for offset in 0..height {
            rows.push(MergeViewRow {
                conflict: segment.conflict_index,
                kind: segment.kind,
                current: current.get(offset).cloned(),
                base: base.get(offset).cloned(),
                incoming: incoming.get(offset).cloned(),
                result: result.get(offset).cloned(),
            });
        }
    }
    rows
}

/// Split a line into plain/changed runs using character-column spans.
fn split_inline_runs(text: &str, spans: &[InlineSpan]) -> Vec<(String, bool)> {
    if spans.is_empty() {
        return vec![(text.to_string(), false)];
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let char_len = chars.len();
    let mut runs = Vec::new();
    let mut cursor = 0usize;
    for span in spans {
        let start = span.start.min(char_len);
        let end = span.end.min(char_len).max(start);
        if start > cursor {
            let byte_start = chars[cursor].0;
            let byte_end = if start < char_len {
                chars[start].0
            } else {
                text.len()
            };
            if byte_end > byte_start {
                runs.push((text[byte_start..byte_end].to_string(), false));
            }
        }
        if end > start {
            let byte_start = chars[start].0;
            let byte_end = if end < char_len {
                chars[end].0
            } else {
                text.len()
            };
            if byte_end > byte_start {
                runs.push((text[byte_start..byte_end].to_string(), true));
            }
        }
        cursor = cursor.max(end);
    }
    if cursor < char_len {
        let byte_start = chars[cursor].0;
        if text.len() > byte_start {
            runs.push((text[byte_start..].to_string(), false));
        }
    }
    runs
}

fn line_text_element(text: &str, spans: &[InlineSpan], changed_class: &'static str) -> Div {
    let mut line = div().class("diff-line-text code");
    for (run, changed) in split_inline_runs(text, spans) {
        let mut span_el = span();
        if changed {
            span_el = span_el.class(changed_class);
        }
        line = line.child(span_el.child(run));
    }
    line
}

fn diff_row_class(kind: DiffRowKind, active: bool) -> &'static str {
    let base = match kind {
        DiffRowKind::Equal => "diff-row",
        DiffRowKind::Modified => "diff-row modified",
        DiffRowKind::Added => "diff-row added",
        DiffRowKind::Removed => "diff-row removed",
    };
    if active {
        match kind {
            DiffRowKind::Equal => "diff-row hunk-active",
            DiffRowKind::Modified => "diff-row modified hunk-active",
            DiffRowKind::Added => "diff-row added hunk-active",
            DiffRowKind::Removed => "diff-row removed hunk-active",
        }
    } else {
        base
    }
}

fn diff_side_class(side: &str, kind: DiffRowKind) -> &'static str {
    match (side, kind) {
        ("left", DiffRowKind::Modified) | ("left", DiffRowKind::Removed) => {
            "diff-cell diff-left removed"
        }
        ("left", DiffRowKind::Added) => "diff-cell diff-left empty",
        ("right", DiffRowKind::Modified) | ("right", DiffRowKind::Added) => {
            "diff-cell diff-right added"
        }
        ("right", DiffRowKind::Removed) => "diff-cell diff-right empty",
        ("left", _) => "diff-cell diff-left",
        _ => "diff-cell diff-right",
    }
}

fn render_diff_side(
    side: &str,
    cell: Option<&DiffCell>,
    kind: DiffRowKind,
    active_line: bool,
) -> Div {
    let mut out = div().class(diff_side_class(side, kind));
    match cell {
        Some(cell) => {
            let num_class = if active_line {
                "diff-line-number active"
            } else {
                "diff-line-number"
            };
            out = out
                .child(div().class(num_class).child(format!("{}", cell.line + 1)));
            let inline_class = if side == "left" {
                "diff-inline-del"
            } else {
                "diff-inline-add"
            };
            out = out.child(line_text_element(&cell.text, &cell.inline, inline_class));
        }
        None => {
            out = out.child(div().class("diff-line-number").child(""));
            out = out.child(div().class("diff-line-text code").child(""));
        }
    }
    out
}

impl Workbench {
    fn diff_viewport_h(&self) -> f32 {
        (self.geom.vp_h - DIFF_TOOLBAR_H - DIFF_HEADER_H - 10.0).max(LINE_H)
    }

    fn merge_viewport_h(&self) -> f32 {
        (self.geom.vp_h - MERGE_TOOLBAR_H - MERGE_HEADER_H - 10.0).max(LINE_H)
    }

    fn clear_other_global_views_for_diff(&mut self) {
        self.collapse_split_for_global_view();
        self.settings_open = false;
        self.keybindings_open = false;
        self.keybinding_recording = None;
        self.active_webview = None;
        self.merge_editor = None;
    }

    fn clear_other_global_views_for_merge(&mut self) {
        self.collapse_split_for_global_view();
        self.settings_open = false;
        self.keybindings_open = false;
        self.keybinding_recording = None;
        self.active_webview = None;
        self.diff_editor = None;
    }

    /// Open a diff editor comparing two files. Returns false and sets a status
    /// message if either file cannot be read.
    pub fn open_diff_editor(
        &mut self,
        left: &Path,
        right: &Path,
        cx: &mut Context<Self>,
    ) -> bool {
        let left_text = match std::fs::read_to_string(left) {
            Ok(text) => text,
            Err(err) => {
                self.status_message = Some(format!("Cannot compare {}: {err}", left.display()));
                cx.notify();
                return false;
            }
        };
        let right_text = match std::fs::read_to_string(right) {
            Ok(text) => text,
            Err(err) => {
                self.status_message = Some(format!("Cannot compare {}: {err}", right.display()));
                cx.notify();
                return false;
            }
        };
        self.open_diff_texts(
            file_label(left),
            left_text,
            Some(left.to_path_buf()),
            file_label(right),
            right_text,
            Some(right.to_path_buf()),
            cx,
        );
        true
    }

    /// Open a diff editor from in-memory buffers (used by Compare with Saved,
    /// Compare with Clipboard, and tests).
    pub fn open_diff_texts(
        &mut self,
        left_label: String,
        left_text: String,
        left_path: Option<PathBuf>,
        right_label: String,
        right_text: String,
        right_path: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.clear_other_global_views_for_diff();
        self.diff_editor = Some(DiffEditorState::new(
            left_label,
            left_text,
            left_path,
            right_label,
            right_text,
            right_path,
        ));
        self.focus = FocusArea::Diff;
        cx.notify();
    }

    /// Open the working-tree change for a Source Control path: index (left)
    /// against the file on disk (right), with hunk stage/revert actions.
    pub fn open_git_working_diff(
        &mut self,
        root: &Path,
        rel_path: &Path,
        cx: &mut Context<Self>,
    ) -> bool {
        let top = match git::repo_root(root) {
            Ok(top) => top,
            Err(err) => {
                self.status_message = Some(err);
                cx.notify();
                return false;
            }
        };
        let index = match git::index_file(&top, rel_path) {
            Ok(index) => index,
            Err(err) => {
                self.status_message = Some(err);
                cx.notify();
                return false;
            }
        };
        let working = std::fs::read_to_string(top.join(rel_path)).unwrap_or_default();
        let old_is_null = index.is_none();
        let left_text = index.unwrap_or_default();
        self.clear_other_global_views_for_diff();
        let mut state = DiffEditorState::new(
            format!("{} (Index)", rel_path.display()),
            left_text,
            None,
            format!("{} (Working Tree)", rel_path.display()),
            working,
            Some(top.join(rel_path)),
        );
        state.git = Some(GitDiffContext {
            repo_root: top,
            rel_path: rel_path.to_path_buf(),
            mode: GitDiffMode::StageWorking,
            old_is_null,
        });
        self.diff_editor = Some(state);
        self.focus = FocusArea::Diff;
        cx.notify();
        true
    }

    /// Open the staged change for a Source Control path: HEAD (left) against
    /// the index (right), with hunk unstage actions.
    pub fn open_git_staged_diff(
        &mut self,
        root: &Path,
        rel_path: &Path,
        cx: &mut Context<Self>,
    ) -> bool {
        let top = match git::repo_root(root) {
            Ok(top) => top,
            Err(err) => {
                self.status_message = Some(err);
                cx.notify();
                return false;
            }
        };
        let head = match git::head_file(&top, rel_path) {
            Ok(head) => head,
            Err(err) => {
                self.status_message = Some(err);
                cx.notify();
                return false;
            }
        };
        let index = match git::index_file(&top, rel_path) {
            Ok(index) => index,
            Err(err) => {
                self.status_message = Some(err);
                cx.notify();
                return false;
            }
        };
        let old_is_null = head.is_none();
        let left_text = head.unwrap_or_default();
        let right_text = index.unwrap_or_default();
        self.clear_other_global_views_for_diff();
        let mut state = DiffEditorState::new(
            format!("{} (HEAD)", rel_path.display()),
            left_text,
            None,
            format!("{} (Index)", rel_path.display()),
            right_text,
            None,
        );
        state.git = Some(GitDiffContext {
            repo_root: top,
            rel_path: rel_path.to_path_buf(),
            mode: GitDiffMode::UnstageStaged,
            old_is_null,
        });
        self.diff_editor = Some(state);
        self.focus = FocusArea::Diff;
        cx.notify();
        true
    }

    fn reopen_git_diff(
        &mut self,
        context: &GitDiffContext,
        active_hunk: usize,
        cx: &mut Context<Self>,
    ) {
        match context.mode {
            GitDiffMode::StageWorking => {
                self.open_git_working_diff(&context.repo_root, &context.rel_path, cx);
            }
            GitDiffMode::UnstageStaged => {
                self.open_git_staged_diff(&context.repo_root, &context.rel_path, cx);
            }
        }
        if let Some(editor) = self.diff_editor.as_mut() {
            if !editor.diff.hunks.is_empty() {
                editor.active_hunk = active_hunk.min(editor.diff.hunks.len() - 1);
            }
        }
        cx.notify();
    }

    fn git_diff_patch_labels(context: &GitDiffContext) -> (String, String) {
        let rel = context.rel_path.display();
        let old = if context.old_is_null {
            "/dev/null".to_string()
        } else {
            format!("a/{rel}")
        };
        (old, format!("b/{rel}"))
    }

    /// Stage the active hunk into the Git index.
    pub fn diff_stage_hunk(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.diff_editor.as_ref() else {
            return;
        };
        let Some(context) = editor.git.clone() else {
            self.status_message = Some("Open a Source Control diff to stage hunks".into());
            cx.notify();
            return;
        };
        if context.mode != GitDiffMode::StageWorking {
            self.status_message = Some("This diff cannot stage hunks".into());
            cx.notify();
            return;
        }
        let active = editor.active_hunk;
        let (old_label, new_label) = Self::git_diff_patch_labels(&context);
        let Some(patch) = editor
            .diff
            .hunk_patch(active, &old_label, &new_label, 3)
        else {
            self.status_message = Some("No difference to stage".into());
            cx.notify();
            return;
        };
        match git::stage_patch(&context.repo_root, &patch) {
            Ok(message) => {
                self.status_message = Some(message);
                self.reopen_git_diff(&context, active, cx);
                self.refresh_git(cx);
            }
            Err(err) => {
                self.status_message = Some(format!("Stage hunk failed: {err}"));
                cx.notify();
            }
        }
    }

    /// Unstage the active hunk from the Git index.
    pub fn diff_unstage_hunk(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.diff_editor.as_ref() else {
            return;
        };
        let Some(context) = editor.git.clone() else {
            self.status_message = Some("Open a staged Source Control diff to unstage hunks".into());
            cx.notify();
            return;
        };
        if context.mode != GitDiffMode::UnstageStaged {
            self.status_message = Some("This diff cannot unstage hunks".into());
            cx.notify();
            return;
        }
        let active = editor.active_hunk;
        let (old_label, new_label) = Self::git_diff_patch_labels(&context);
        let Some(patch) = editor
            .diff
            .hunk_patch(active, &old_label, &new_label, 3)
        else {
            self.status_message = Some("No difference to unstage".into());
            cx.notify();
            return;
        };
        match git::unstage_patch(&context.repo_root, &patch) {
            Ok(message) => {
                self.status_message = Some(message);
                self.reopen_git_diff(&context, active, cx);
                self.refresh_git(cx);
            }
            Err(err) => {
                self.status_message = Some(format!("Unstage hunk failed: {err}"));
                cx.notify();
            }
        }
    }

    /// Revert the active hunk in the working tree back to the index version.
    pub fn diff_revert_hunk(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.diff_editor.as_mut() else {
            return;
        };
        let Some(context) = editor.git.clone() else {
            self.status_message = Some("Open a Source Control diff to revert hunks".into());
            cx.notify();
            return;
        };
        if context.mode != GitDiffMode::StageWorking {
            self.status_message = Some("This diff cannot revert hunks".into());
            cx.notify();
            return;
        }
        let active = editor.active_hunk;
        let Some(updated) = editor.diff.accept_hunk_into_right(active) else {
            self.status_message = Some("No difference to revert".into());
            cx.notify();
            return;
        };
        let path = context.repo_root.join(&context.rel_path);
        match std::fs::write(&path, updated) {
            Ok(()) => {
                self.status_message = Some(format!("Reverted hunk in {}", context.rel_path.display()));
                self.reopen_git_diff(&context, active, cx);
                self.refresh_git(cx);
            }
            Err(err) => {
                self.status_message = Some(format!("Revert hunk failed: {err}"));
                cx.notify();
            }
        }
    }

    /// Open a three-way merge editor from `PATH1 PATH2 BASE RESULT`.
    pub fn open_merge_editor(
        &mut self,
        current_path: &Path,
        incoming_path: &Path,
        base_path: &Path,
        result_path: &Path,
        cx: &mut Context<Self>,
    ) -> bool {
        let current_text = match std::fs::read_to_string(current_path) {
            Ok(text) => text,
            Err(err) => {
                self.status_message =
                    Some(format!("Cannot read {}: {err}", current_path.display()));
                cx.notify();
                return false;
            }
        };
        let incoming_text = match std::fs::read_to_string(incoming_path) {
            Ok(text) => text,
            Err(err) => {
                self.status_message =
                    Some(format!("Cannot read {}: {err}", incoming_path.display()));
                cx.notify();
                return false;
            }
        };
        // A missing/empty base is valid for add/add merges.
        let base_text = std::fs::read_to_string(base_path).unwrap_or_default();
        self.clear_other_global_views_for_merge();
        self.merge_editor = Some(MergeEditorState::new(
            current_path.to_path_buf(),
            incoming_path.to_path_buf(),
            base_path.to_path_buf(),
            result_path.to_path_buf(),
            &current_text,
            &incoming_text,
            &base_text,
        ));
        self.focus = FocusArea::Merge;
        cx.notify();
        true
    }

    pub fn close_diff_editor(&mut self, cx: &mut Context<Self>) {
        self.diff_editor = None;
        if self.focus == FocusArea::Diff {
            self.focus = FocusArea::Editor;
        }
        cx.notify();
    }

    pub fn close_merge_editor(&mut self, cx: &mut Context<Self>) {
        self.merge_editor = None;
        if self.focus == FocusArea::Merge {
            self.focus = FocusArea::Editor;
        }
        cx.notify();
    }

    pub fn diff_compare_saved(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.active_doc() else {
            self.status_message = Some("Open a file to compare with saved".into());
            cx.notify();
            return;
        };
        let Some(path) = open.doc.path.clone() else {
            self.status_message = Some("Save the file before comparing with saved".into());
            cx.notify();
            return;
        };
        let right_text = open.doc.text();
        let saved_text = std::fs::read_to_string(&path).unwrap_or_default();
        let label = file_label(&path);
        self.open_diff_texts(
            "Saved".to_string(),
            saved_text,
            None,
            label,
            right_text,
            Some(path),
            cx,
        );
    }

    pub fn diff_compare_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.active_doc() else {
            self.status_message = Some("Open a file to compare with the clipboard".into());
            cx.notify();
            return;
        };
        let right_text = open.doc.text();
        let path = open.doc.path.clone();
        let right_label = path
            .as_deref()
            .map(file_label)
            .or_else(|| open.untitled.clone())
            .unwrap_or_else(|| "Untitled".to_string());
        let clipboard = window.read_clipboard().unwrap_or_default();
        self.open_diff_texts(
            "Clipboard".to_string(),
            clipboard,
            None,
            right_label,
            right_text,
            path,
            cx,
        );
    }

    pub fn diff_scroll(&mut self, delta: f32) {
        let vp_h = self.diff_viewport_h();
        let Some(editor) = self.diff_editor.as_mut() else {
            return;
        };
        editor.scroll_y -= delta * LINE_H * 3.0;
        let max_y = (editor.diff.rows.len() as f32 * LINE_H - vp_h).max(0.0);
        editor.scroll_y = editor.scroll_y.clamp(0.0, max_y);
    }

    fn diff_scroll_to_active_hunk(&mut self) {
        let vp_h = self.diff_viewport_h();
        let Some(editor) = self.diff_editor.as_mut() else {
            return;
        };
        let Some(range) = editor.active_hunk_range() else {
            return;
        };
        editor.scroll_y = (range.start as f32 * LINE_H - vp_h * 0.35).max(0.0);
        let max_y = (editor.diff.rows.len() as f32 * LINE_H - vp_h).max(0.0);
        editor.scroll_y = editor.scroll_y.clamp(0.0, max_y);
    }

    pub fn diff_next_hunk(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.diff_editor.as_mut() else {
            return;
        };
        if editor.diff.hunks.is_empty() {
            cx.notify();
            return;
        }
        editor.active_hunk = (editor.active_hunk + 1) % editor.diff.hunks.len();
        self.diff_scroll_to_active_hunk();
        cx.notify();
    }

    pub fn diff_prev_hunk(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.diff_editor.as_mut() else {
            return;
        };
        if editor.diff.hunks.is_empty() {
            cx.notify();
            return;
        }
        let len = editor.diff.hunks.len();
        editor.active_hunk = (editor.active_hunk + len - 1) % len;
        self.diff_scroll_to_active_hunk();
        cx.notify();
    }

    /// Replace the current hunk in the right side with the left side text.
    pub fn diff_accept_left_into_right(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.diff_editor.as_mut() else {
            return;
        };
        let Some(updated) = editor.diff.accept_hunk_into_right(editor.active_hunk) else {
            self.status_message = Some("No difference to apply".into());
            cx.notify();
            return;
        };
        editor.right_text = updated;
        editor.rebuild();
        self.status_message = Some("Applied left change to right".into());
        cx.notify();
    }

    /// Replace the current hunk in the left side with the right side text.
    pub fn diff_accept_right_into_left(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.diff_editor.as_mut() else {
            return;
        };
        let Some(updated) = editor.diff.accept_hunk_into_left(editor.active_hunk) else {
            self.status_message = Some("No difference to apply".into());
            cx.notify();
            return;
        };
        editor.left_text = updated;
        editor.rebuild();
        self.status_message = Some("Applied right change to left".into());
        cx.notify();
    }

    pub fn diff_swap_sides(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.diff_editor.as_mut() else {
            return;
        };
        std::mem::swap(&mut editor.left_text, &mut editor.right_text);
        std::mem::swap(&mut editor.left_saved_text, &mut editor.right_saved_text);
        std::mem::swap(&mut editor.left_path, &mut editor.right_path);
        std::mem::swap(&mut editor.left_label, &mut editor.right_label);
        editor.rebuild();
        cx.notify();
    }

    pub fn diff_toggle_inline(&mut self, cx: &mut Context<Self>) {
        if let Some(editor) = self.diff_editor.as_mut() {
            editor.inline = !editor.inline;
            cx.notify();
        }
    }

    pub fn diff_save(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.diff_editor.as_mut() else {
            return;
        };
        let Some(path) = editor.right_path.clone() else {
            self.status_message = Some("The right side is not backed by a file".into());
            cx.notify();
            return;
        };
        match std::fs::write(&path, &editor.right_text) {
            Ok(()) => {
                editor.right_saved_text = editor.right_text.clone();
                self.status_message = Some(format!("Saved {}", path.display()));
            }
            Err(err) => {
                self.status_message = Some(format!("Save failed: {err}"));
            }
        }
        cx.notify();
    }

    pub fn merge_scroll(&mut self, delta: f32) {
        let vp_h = self.merge_viewport_h();
        let Some(editor) = self.merge_editor.as_mut() else {
            return;
        };
        editor.scroll_y -= delta * LINE_H * 3.0;
        let max_y = (editor.layout.len() as f32 * LINE_H - vp_h).max(0.0);
        editor.scroll_y = editor.scroll_y.clamp(0.0, max_y);
    }

    fn merge_scroll_to_active_conflict(&mut self) {
        let vp_h = self.merge_viewport_h();
        let Some(editor) = self.merge_editor.as_mut() else {
            return;
        };
        let active = editor.active_conflict;
        let Some(row_index) = editor
            .layout
            .iter()
            .position(|row| row.conflict == Some(active))
        else {
            return;
        };
        editor.scroll_y = (row_index as f32 * LINE_H - vp_h * 0.35).max(0.0);
        let max_y = (editor.layout.len() as f32 * LINE_H - vp_h).max(0.0);
        editor.scroll_y = editor.scroll_y.clamp(0.0, max_y);
    }

    pub fn merge_select_conflict(&mut self, conflict: usize, cx: &mut Context<Self>) {
        if let Some(editor) = self.merge_editor.as_mut() {
            if conflict < editor.merge.conflict_count {
                editor.active_conflict = conflict;
                self.merge_scroll_to_active_conflict();
                self.focus = FocusArea::Merge;
                cx.notify();
            }
        }
    }

    pub fn merge_next_conflict(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.merge_editor.as_mut() else {
            return;
        };
        if editor.merge.conflict_count == 0 {
            cx.notify();
            return;
        }
        editor.active_conflict = (editor.active_conflict + 1) % editor.merge.conflict_count;
        self.merge_scroll_to_active_conflict();
        cx.notify();
    }

    pub fn merge_prev_conflict(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.merge_editor.as_mut() else {
            return;
        };
        if editor.merge.conflict_count == 0 {
            cx.notify();
            return;
        }
        let count = editor.merge.conflict_count;
        editor.active_conflict = (editor.active_conflict + count - 1) % count;
        self.merge_scroll_to_active_conflict();
        cx.notify();
    }

    fn merge_resolve_active(&mut self, choice: MergeChoice, cx: &mut Context<Self>) {
        let Some(editor) = self.merge_editor.as_mut() else {
            return;
        };
        if editor.merge.conflict_count == 0 {
            self.status_message = Some("No conflicts to resolve".into());
            cx.notify();
            return;
        }
        let active = editor.active_conflict;
        if editor.merge.set_choice(active, choice) {
            editor.rebuild_layout();
            self.status_message = Some(match choice {
                MergeChoice::Current => "Accepted current change".into(),
                MergeChoice::Incoming => "Accepted incoming change".into(),
                MergeChoice::Both => "Accepted both changes".into(),
                MergeChoice::Base => "Accepted base".into(),
                MergeChoice::Unresolved => "Marked conflict unresolved".into(),
            });
        }
        self.focus = FocusArea::Merge;
        cx.notify();
    }

    pub fn merge_accept_current(&mut self, cx: &mut Context<Self>) {
        self.merge_resolve_active(MergeChoice::Current, cx);
    }

    pub fn merge_accept_incoming(&mut self, cx: &mut Context<Self>) {
        self.merge_resolve_active(MergeChoice::Incoming, cx);
    }

    pub fn merge_accept_both(&mut self, cx: &mut Context<Self>) {
        self.merge_resolve_active(MergeChoice::Both, cx);
    }

    pub fn merge_accept_base(&mut self, cx: &mut Context<Self>) {
        self.merge_resolve_active(MergeChoice::Base, cx);
    }

    pub fn merge_accept_all(&mut self, choice: MergeChoice, cx: &mut Context<Self>) {
        let Some(editor) = self.merge_editor.as_mut() else {
            return;
        };
        if editor.merge.conflict_count == 0 {
            self.status_message = Some("No conflicts to resolve".into());
            cx.notify();
            return;
        }
        editor.merge.resolve_all(Some(choice));
        editor.rebuild_layout();
        self.status_message = Some(match choice {
            MergeChoice::Current => "Accepted current change for all conflicts".into(),
            MergeChoice::Incoming => "Accepted incoming change for all conflicts".into(),
            MergeChoice::Both => "Accepted both changes for all conflicts".into(),
            MergeChoice::Base => "Accepted base for all conflicts".into(),
            MergeChoice::Unresolved => "Reset all conflicts".into(),
        });
        cx.notify();
    }

    pub fn merge_toggle_base(&mut self, cx: &mut Context<Self>) {
        if let Some(editor) = self.merge_editor.as_mut() {
            editor.show_base = !editor.show_base;
            cx.notify();
        }
    }

    fn write_merge_result(&mut self, require_resolved: bool, cx: &mut Context<Self>) {
        let Some(editor) = self.merge_editor.as_mut() else {
            return;
        };
        if require_resolved && editor.merge.unresolved_conflicts() > 0 {
            let remaining = editor.merge.unresolved_conflicts();
            self.status_message = Some(format!(
                "Resolve {remaining} remaining conflict{} before completing the merge",
                if remaining == 1 { "" } else { "s" }
            ));
            cx.notify();
            return;
        }
        let text = editor.merge.resolved_text();
        match std::fs::write(&editor.result_path, text) {
            Ok(()) => {
                self.status_message = Some(format!("Saved merge result to {}", editor.result_path.display()));
            }
            Err(err) => {
                self.status_message = Some(format!("Merge save failed: {err}"));
            }
        }
        cx.notify();
    }

    pub fn merge_save_result(&mut self, cx: &mut Context<Self>) {
        self.write_merge_result(false, cx);
    }

    pub fn merge_complete(&mut self, cx: &mut Context<Self>) {
        self.write_merge_result(true, cx);
    }

    // ---- key handling -----------------------------------------------------

    pub(super) fn diff_key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = e.keystroke.key.as_str();
        match key {
            "Escape" => self.close_diff_editor(cx),
            "F7" if e.keystroke.modifiers.shift => self.diff_prev_hunk(cx),
            "F7" => self.diff_next_hunk(cx),
            "Down" => self.diff_scroll(-1.0),
            "Up" => self.diff_scroll(1.0),
            "PageDown" => self.diff_scroll(-10.0),
            "PageUp" => self.diff_scroll(10.0),
            "Return" => self.diff_next_hunk(cx),
            _ => {
                let _ = cx;
            }
        }
    }

    pub(super) fn merge_key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = e.keystroke.key.as_str();
        match key {
            "Escape" => self.close_merge_editor(cx),
            "F7" if e.keystroke.modifiers.shift => self.merge_prev_conflict(cx),
            "F7" | "Return" => self.merge_next_conflict(cx),
            "Down" => self.merge_scroll(-1.0),
            "Up" => self.merge_scroll(1.0),
            "PageDown" => self.merge_scroll(-10.0),
            "PageUp" => self.merge_scroll(10.0),
            _ => {
                let _ = cx;
            }
        }
    }

    // ---- rendering --------------------------------------------------------

    fn render_diff_toolbar(&mut self, cx: &mut Context<Self>) -> Div {
        let Some(editor) = self.diff_editor.as_ref() else {
            return div().class("diff-toolbar");
        };
        let hunk_count = editor.diff.hunks.len();
        let active = editor.active_hunk;
        let inline = editor.inline;
        let right_dirty = editor.right_dirty();
        let left_label = editor.left_label.clone();
        let right_label = editor.right_label.clone();
        let git_mode = editor.git.as_ref().map(|context| context.mode);
        let title = format!("Diff: {left_label} ↔ {right_label}");
        let info = if editor.diff.truncated {
            "Diff truncated (file too large)".to_string()
        } else if hunk_count == 0 {
            "No differences".to_string()
        } else {
            format!("Change {} of {}", active.min(hunk_count - 1) + 1, hunk_count)
        };
        let toolbar = div()
            .id("diff-toolbar")
            .class("diff-toolbar")

            .child(div().class("diff-title").child(title))
            .child(div().class("diff-info").child(info))
            .child(
                div()
                    .id("diff-prev")
                    .class("diff-btn")
                    .title("Go to Previous Difference (F8)")
                    .on_click(cx.listener(|this, _, _, cx| this.diff_prev_hunk(cx)))
                    .child("Prev"),
            )
            .child(
                div()
                    .id("diff-next")
                    .class("diff-btn")
                    .title("Go to Next Difference (F7)")
                    .on_click(cx.listener(|this, _, _, cx| this.diff_next_hunk(cx)))
                    .child("Next"),
            )
            .child(
                div()
                    .id("diff-accept-left")
                    .class("diff-btn")
                    .title("Apply the left side of the current change to the right")
                    .on_click(cx.listener(|this, _, _, cx| this.diff_accept_left_into_right(cx)))
                    .child("Accept Left"),
            )
            .child(
                div()
                    .id("diff-accept-right")
                    .class("diff-btn")
                    .title("Apply the right side of the current change to the left")
                    .on_click(cx.listener(|this, _, _, cx| this.diff_accept_right_into_left(cx)))
                    .child("Accept Right"),
            );
        let toolbar = match git_mode {
            Some(GitDiffMode::StageWorking) => toolbar
                .child(
                    div()
                        .id("diff-stage-hunk")
                        .class("diff-btn")
                        .title("Stage the current hunk")
                        .on_click(cx.listener(|this, _, _, cx| this.diff_stage_hunk(cx)))
                        .child("Stage Hunk"),
                )
                .child(
                    div()
                        .id("diff-revert-hunk")
                        .class("diff-btn")
                        .title("Revert the current hunk in the working tree")
                        .on_click(cx.listener(|this, _, _, cx| this.diff_revert_hunk(cx)))
                        .child("Revert Hunk"),
                ),
            Some(GitDiffMode::UnstageStaged) => toolbar.child(
                div()
                    .id("diff-unstage-hunk")
                    .class("diff-btn")
                    .title("Unstage the current hunk")
                    .on_click(cx.listener(|this, _, _, cx| this.diff_unstage_hunk(cx)))
                    .child("Unstage Hunk"),
            ),
            None => toolbar,
        };
        let toolbar = toolbar
            .child(
                div()
                    .id("diff-swap")
                    .class("diff-btn")
                    .on_click(cx.listener(|this, _, _, cx| this.diff_swap_sides(cx)))
                    .child("Swap Sides"),
            )
            .child(
                div()
                    .id("diff-inline-toggle")
                    .class("diff-btn")
                    .on_click(cx.listener(|this, _, _, cx| this.diff_toggle_inline(cx)))
                    .child(if inline { "Side by Side" } else { "Inline" }),
            )
            .child(
                div()
                    .id("diff-save")
                    .class(if right_dirty {
                        "diff-btn primary dirty"
                    } else {
                        "diff-btn"
                    })
                    .title("Save the right side")
                    .on_click(cx.listener(|this, _, _, cx| this.diff_save(cx)))
                    .child(if right_dirty { "Save*" } else { "Save" }),
            )
            .child(
                div()
                    .id("diff-close")
                    .class("diff-btn")
                    .on_click(cx.listener(|this, _, _, cx| this.close_diff_editor(cx)))
                    .child(icons::icon(icons::CLOSE)),
            );
        toolbar
    }

    fn render_diff_editor_body(&self, cx: &mut Context<Self>) -> Div {
        let Some(editor) = self.diff_editor.as_ref() else {
            return div().class("diff-editor");
        };
        if editor.diff.rows.is_empty() {
            return div()
                .id("diff-viewport")
                .class("diff-viewport")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::Diff;
                    cx.notify();
                }))
                .child(
                    div()
                        .class("diff-empty")
                        .child("The two sides are identical."),
                );
        }
        let vp_h = (self.geom.vp_h - DIFF_TOOLBAR_H - DIFF_HEADER_H - 10.0).max(LINE_H);
        let visible_rows = (vp_h / LINE_H).ceil() as usize + 3;
        let first_row = ((editor.scroll_y / LINE_H).floor().max(0.0) as usize)
            .min(editor.diff.rows.len().saturating_sub(1));
        let last_row = (first_row + visible_rows).min(editor.diff.rows.len());
        let active_range = editor.active_hunk_range();
        let inline = editor.inline;
        let mut rows = Vec::with_capacity(last_row - first_row);
        for row_idx in first_row..last_row {
            let row = &editor.diff.rows[row_idx];
            let active = active_range
                .as_ref()
                .is_some_and(|range| range.contains(&row_idx));
            let y = row_idx as f32 * LINE_H - editor.scroll_y;
            if inline {
                let (cell, marker, marker_class, inline_class) = match row.kind {
                    DiffRowKind::Equal => (row.right.as_ref().or(row.left.as_ref()), " ", "diff-marker", "diff-inline-add"),
                    DiffRowKind::Modified => (row.right.as_ref().or(row.left.as_ref()), "~", "diff-marker modified", "diff-inline-add"),
                    DiffRowKind::Added => (row.right.as_ref(), "+", "diff-marker added", "diff-inline-add"),
                    DiffRowKind::Removed => (row.left.as_ref(), "-", "diff-marker removed", "diff-inline-del"),
                };
                let mut line = div()
                    .id(format!("diff-row-{row_idx}"))
                    .class(diff_row_class(row.kind, active))
                    .top(px(y))
                    .child(div().class(marker_class).child(marker));
                if let Some(cell) = cell {
                    line = line.child(div().class("diff-line-number").child(format!("{}", cell.line + 1)));
                    line = line.child(line_text_element(&cell.text, &cell.inline, inline_class));
                } else {
                    line = line
                        .child(div().class("diff-line-number").child(""))
                        .child(div().class("diff-line-text code").child(""));
                }
                rows.push(line);
            } else {
                let left = render_diff_side("left", row.left.as_ref(), row.kind, active);
                let right = render_diff_side("right", row.right.as_ref(), row.kind, active);
                rows.push(
                    div()
                        .id(format!("diff-row-{row_idx}"))
                        .class(diff_row_class(row.kind, active))
                        .top(px(y))
                        .child(left)
                        .child(right),
                );
            }
        }
        div()
            .id("diff-viewport")
            .class("diff-viewport")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::Diff;
                    cx.notify();
                }),
            )
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, cx| {
                this.diff_scroll(e.delta);
                cx.stop_propagation();
                cx.notify();
            }))
            .children(rows)
    }

    /// Full diff editor surface rendered as the editor-area global tab.
    pub(crate) fn render_diff_editor(&mut self, cx: &mut Context<Self>) -> Div {
        let Some(editor) = self.diff_editor.as_ref() else {
            return div().class("diff-editor");
        };
        let headers = if editor.inline {
            div().class("diff-headers")
        } else {
            let left_dirty = editor.left_dirty();
            let right_dirty = editor.right_dirty();
            let left_name = if left_dirty {
                format!("{} *", editor.left_label)
            } else {
                editor.left_label.clone()
            };
            let right_name = if right_dirty {
                format!("{} *", editor.right_label)
            } else {
                editor.right_label.clone()
            };
            div()
                .class("diff-headers")
                .child(div().class("diff-header diff-header-left").child(left_name))
                .child(div().class("diff-header diff-header-right").child(right_name))
        };
        let toolbar = self.render_diff_toolbar(cx);
        let body = self.render_diff_editor_body(cx);
        div()
            .id("diff-editor")
            .class("diff-editor diff-page")

            .child(toolbar)
            .child(headers)
            .child(body)
    }

    fn merge_button(
        id: &'static str,
        label: &str,
        title: &str,
        cx: &mut Context<Self>,
        handler: impl Fn(&mut Workbench, &mut Context<Workbench>) + 'static,
    ) -> Div {
        div()
            .id(id)
            .class("diff-btn")
            .title(title.to_string())
            .on_click(cx.listener(move |this, _, _, cx| handler(this, cx)))
            .child(label.to_string())
    }

    fn render_merge_toolbar(&mut self, cx: &mut Context<Self>) -> Div {
        let Some(editor) = self.merge_editor.as_ref() else {
            return div().class("diff-toolbar");
        };
        let result_label = editor.result_label.clone();
        let conflict_count = editor.merge.conflict_count;
        let unresolved = editor.merge.unresolved_conflicts();
        let active = editor.active_conflict;
        let show_base = editor.show_base;
        let info = if editor.merge.truncated {
            "Merge truncated (files too large)".to_string()
        } else if conflict_count == 0 {
            "No conflicts".to_string()
        } else {
            format!(
                "Conflict {} of {} ({} unresolved)",
                active.min(conflict_count - 1) + 1,
                conflict_count,
                unresolved
            )
        };
        let prev = Self::merge_button(
            "merge-prev",
            "Prev",
            "Go to Previous Conflict (F8)",
            cx,
            |this, cx| this.merge_prev_conflict(cx),
        );
        let next = Self::merge_button(
            "merge-next",
            "Next",
            "Go to Next Conflict (F7)",
            cx,
            |this, cx| this.merge_next_conflict(cx),
        );
        let accept_current = Self::merge_button(
            "merge-accept-current",
            "Accept Current",
            "Accept the current (left) side of this conflict",
            cx,
            |this, cx| this.merge_accept_current(cx),
        );
        let accept_incoming = Self::merge_button(
            "merge-accept-incoming",
            "Accept Incoming",
            "Accept the incoming (right) side of this conflict",
            cx,
            |this, cx| this.merge_accept_incoming(cx),
        );
        let accept_both = Self::merge_button(
            "merge-accept-both",
            "Accept Both",
            "Accept both sides of this conflict",
            cx,
            |this, cx| this.merge_accept_both(cx),
        );
        let accept_base = Self::merge_button(
            "merge-accept-base",
            "Accept Base",
            "Accept the base version of this conflict",
            cx,
            |this, cx| this.merge_accept_base(cx),
        );
        let all_current = Self::merge_button(
            "merge-accept-all-current",
            "All Current",
            "Accept the current side for every conflict",
            cx,
            |this, cx| this.merge_accept_all(MergeChoice::Current, cx),
        );
        let all_incoming = Self::merge_button(
            "merge-accept-all-incoming",
            "All Incoming",
            "Accept the incoming side for every conflict",
            cx,
            |this, cx| this.merge_accept_all(MergeChoice::Incoming, cx),
        );
        let toggle_base = Self::merge_button(
            "merge-toggle-base",
            if show_base { "Hide Base" } else { "Compare Base" },
            "Toggle the base comparison pane",
            cx,
            |this, cx| this.merge_toggle_base(cx),
        );
        let complete = Self::merge_button(
            "merge-complete",
            "Complete Merge",
            "Write the resolved result (requires all conflicts resolved)",
            cx,
            |this, cx| this.merge_complete(cx),
        );
        let save = Self::merge_button(
            "merge-save",
            "Save Result",
            "Write the result, including conflict markers for unresolved conflicts",
            cx,
            |this, cx| this.merge_save_result(cx),
        );
        let close = Self::merge_button(
            "merge-close",
            "Close",
            "Close the merge editor",
            cx,
            |this, cx| this.close_merge_editor(cx),
        );
        div()
            .id("merge-toolbar")
            .class("diff-toolbar merge-toolbar")
            .child(div().class("diff-title").child(format!("Merge: {result_label}")))
            .child(div().class("diff-info").child(info))
            .child(prev)
            .child(next)
            .child(accept_current)
            .child(accept_incoming)
            .child(accept_both)
            .child(accept_base)
            .child(all_current)
            .child(all_incoming)
            .child(toggle_base)
            .child(complete)
            .child(save)
            .child(close)
    }

    fn render_merge_cell(
        text: Option<&str>,
        pane: &'static str,
        row_kind: MergeSegmentKind,
        conflict_active: bool,
    ) -> Div {
        let mut class = match pane {
            "current" => "merge-cell merge-current",
            "base" => "merge-cell merge-base",
            "incoming" => "merge-cell merge-incoming",
            _ => "merge-cell merge-result",
        };
        if conflict_active {
            class = match pane {
                "current" => "merge-cell merge-current conflict-active",
                "base" => "merge-cell merge-base conflict-active",
                "incoming" => "merge-cell merge-incoming conflict-active",
                _ => "merge-cell merge-result conflict-active",
            };
        } else if matches!(row_kind, MergeSegmentKind::Conflict) {
            class = match pane {
                "current" => "merge-cell merge-current conflict",
                "base" => "merge-cell merge-base conflict",
                "incoming" => "merge-cell merge-incoming conflict",
                _ => "merge-cell merge-result conflict",
            };
        } else if matches!(row_kind, MergeSegmentKind::Current) && pane == "current" {
            class = "merge-cell merge-current changed";
        } else if matches!(row_kind, MergeSegmentKind::Incoming) && pane == "incoming" {
            class = "merge-cell merge-incoming changed";
        }
        let mut cell = div().class(class);
        match text {
            Some(text) => {
                cell = cell.child(div().class("merge-line code").child(text.to_string()));
            }
            None => {
                cell = cell.child(div().class("merge-line code").child(""));
            }
        }
        cell
    }

    fn render_merge_editor_body(&self, cx: &mut Context<Self>) -> Div {
        let Some(editor) = self.merge_editor.as_ref() else {
            return div().class("merge-editor");
        };
        if editor.layout.is_empty() {
            return div()
                .id("merge-viewport")
                .class("diff-viewport merge-viewport")
                .child(
                    div()
                        .class("diff-empty")
                        .child("Both sides are empty."),
                );
        }
        let vp_h = (self.geom.vp_h - MERGE_TOOLBAR_H - MERGE_HEADER_H - 10.0).max(LINE_H);
        let visible_rows = (vp_h / LINE_H).ceil() as usize + 3;
        let first_row = ((editor.scroll_y / LINE_H).floor().max(0.0) as usize)
            .min(editor.layout.len().saturating_sub(1));
        let last_row = (first_row + visible_rows).min(editor.layout.len());
        let show_base = editor.show_base;
        let active_conflict = editor.active_conflict;
        let mut rows = Vec::with_capacity(last_row - first_row);
        for row_idx in first_row..last_row {
            let row = &editor.layout[row_idx];
            let y = row_idx as f32 * LINE_H - editor.scroll_y;
            let is_active = row.conflict == Some(active_conflict);
            let row_class = if row.conflict.is_some() {
                if is_active {
                    "merge-row conflict active"
                } else {
                    "merge-row conflict"
                }
            } else {
                "merge-row"
            };
            let mut row_div = div()
                .id(format!("merge-row-{row_idx}"))
                .class(row_class)
                .top(px(y));
            if show_base {
                row_div = row_div.child(Self::render_merge_cell(
                    row.base.as_deref(),
                    "base",
                    row.kind,
                    is_active,
                ));
            }
            row_div = row_div
                .child(Self::render_merge_cell(
                    row.current.as_deref(),
                    "current",
                    row.kind,
                    is_active,
                ))
                .child(Self::render_merge_cell(
                    row.incoming.as_deref(),
                    "incoming",
                    row.kind,
                    is_active,
                ))
                .child(Self::render_merge_cell(
                    row.result.as_deref(),
                    "result",
                    row.kind,
                    is_active,
                ));
            if let Some(conflict) = row.conflict {
                row_div = row_div.on_click(cx.listener(move |this, _, _, cx| {
                    this.merge_select_conflict(conflict, cx);
                }));
            }
            rows.push(row_div);
        }
        div()
            .id("merge-viewport")
            .class("diff-viewport merge-viewport")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::Merge;
                    cx.notify();
                }),
            )
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, cx| {
                this.merge_scroll(e.delta);
                cx.stop_propagation();
                cx.notify();
            }))
            .children(rows)
    }

    /// Full merge editor surface rendered as the editor-area global tab.
    pub(crate) fn render_merge_editor(&mut self, cx: &mut Context<Self>) -> Div {
        let Some(editor) = self.merge_editor.as_ref() else {
            return div().class("merge-editor");
        };
        let show_base = editor.show_base;
        let current = editor.current_label.clone();
        let base = editor.base_label.clone();
        let incoming = editor.incoming_label.clone();
        let result = editor.result_label.clone();
        let mut headers = div().class("diff-headers merge-headers");
        if show_base {
            headers = headers.child(div().class("diff-header").child(format!("Base: {base}")));
        }
        headers = headers
            .child(div().class("diff-header").child(format!("Current: {current}")))
            .child(div().class("diff-header").child(format!("Incoming: {incoming}")))
            .child(div().class("diff-header").child(format!("Result: {result}")));
        let toolbar = self.render_merge_toolbar(cx);
        let body = self.render_merge_editor_body(cx);
        div()
            .id("merge-editor")
            .class("merge-editor diff-page")
            .child(toolbar)
            .child(headers)
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_runs_map_character_spans_to_byte_slices() {
        let text = "aébc";
        // Character indices: 0 'a', 1 'é', 2 'b', 3 'c'.
        let runs = split_inline_runs(text, &[InlineSpan { start: 1, end: 3 }]);
        assert_eq!(
            runs,
            vec![
                ("a".to_string(), false),
                ("éb".to_string(), true),
                ("c".to_string(), false),
            ]
        );
    }

    #[test]
    fn merge_segment_result_text_matches_resolved_text() {
        let base = "one\ntwo\nthree\n";
        let current = "ONE\ntwo\nthree\n";
        let incoming = "one\nTWO\nthree\n";
        let mut merge = MergeDocument::new(base, current, incoming);
        assert_eq!(merge.conflict_count, 1);
        let expected = merge.resolved_text();
        let mut built = String::new();
        for segment in &merge.segments {
            built.push_str(&merge_segment_result_text(&merge, segment));
        }
        assert_eq!(built, expected);
        merge.set_choice(0, MergeChoice::Incoming);
        let mut built = String::new();
        for segment in &merge.segments {
            built.push_str(&merge_segment_result_text(&merge, segment));
        }
        assert_eq!(built, merge.resolved_text());
    }

    #[test]
    fn diff_state_rebuilds_and_tracks_dirty_sides() {
        let mut state = DiffEditorState::new(
            "left".into(),
            "one\ntwo\n".into(),
            None,
            "right".into(),
            "one\nTWO\n".into(),
            None,
        );
        assert!(!state.left_dirty());
        assert!(!state.right_dirty());
        assert_eq!(state.diff.hunks.len(), 1);
        let updated = state.diff.accept_hunk_into_right(0).unwrap();
        state.right_text = updated;
        state.rebuild();
        assert!(state.right_dirty());
        assert!(state.diff.is_identical());
        assert_eq!(state.active_hunk, 0);
    }
}
