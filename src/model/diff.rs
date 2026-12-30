//! Line-oriented diff and three-way merge models.
//!
//! The actual edit-script and merge algorithms come from the `similar` crate;
//! this module only adapts its ops into UI-friendly rows, hunks and merge
//! segments and provides bounded hunk/conflict resolution helpers.

use std::ops::Range;
use std::time::Duration;

use similar::{
    Algorithm, ChangeTag, DiffOp, MergeResolution as SimilarMergeResolution, TextDiff,
    TextMerge,
};

/// Hard cap on the combined line count of the two inputs shown in a diff
/// editor. Larger comparisons are reported as truncated instead of stalling
/// the UI thread.
pub const MAX_DIFF_TOTAL_LINES: usize = 200_000;
/// Deadline handed to `similar` so pathological inputs degrade gracefully.
const DIFF_TIMEOUT: Duration = Duration::from_millis(750);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffRowKind {
    Equal,
    Modified,
    Added,
    Removed,
}

/// A character-column range highlighted within one side of a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InlineSpan {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffCell {
    /// Zero-based logical line index in the corresponding document.
    pub line: usize,
    pub text: String,
    pub inline: Vec<InlineSpan>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffRow {
    pub kind: DiffRowKind,
    pub left: Option<DiffCell>,
    pub right: Option<DiffCell>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffHunk {
    /// Changed line range in the old/left document.
    pub old_range: Range<usize>,
    /// Changed line range in the new/right document.
    pub new_range: Range<usize>,
    /// Row range in `LineDiff::rows`.
    pub row_range: Range<usize>,
}

/// Line diff plus hunk metadata for side-by-side/inline rendering and
/// accept/reject operations.
#[derive(Clone, Debug)]
pub struct LineDiff {
    old_lines: Vec<String>,
    new_lines: Vec<String>,
    old_trailing_newline: bool,
    new_trailing_newline: bool,
    pub rows: Vec<DiffRow>,
    pub hunks: Vec<DiffHunk>,
    pub truncated: bool,
}

impl LineDiff {
    pub fn from_texts(old: &str, new: &str) -> Self {
        let (old_lines, old_trailing_newline) = split_lines(old);
        let (new_lines, new_trailing_newline) = split_lines(new);
        let mut diff = Self {
            old_lines,
            new_lines,
            old_trailing_newline,
            new_trailing_newline,
            rows: Vec::new(),
            hunks: Vec::new(),
            truncated: false,
        };
        if diff.old_lines.len().saturating_add(diff.new_lines.len()) > MAX_DIFF_TOTAL_LINES {
            diff.truncated = true;
            // Keep a navigable result without running an unbounded diff: mark
            // all old lines removed then all new lines added in one hunk.
            for (line, text) in diff.old_lines.iter().enumerate() {
                diff.rows.push(DiffRow {
                    kind: DiffRowKind::Removed,
                    left: Some(DiffCell {
                        line,
                        text: text.clone(),
                        inline: Vec::new(),
                    }),
                    right: None,
                });
            }
            let old_len = diff.old_lines.len();
            let mut new_rows = Vec::with_capacity(diff.new_lines.len());
            for (line, text) in diff.new_lines.iter().enumerate() {
                new_rows.push(DiffRow {
                    kind: DiffRowKind::Added,
                    left: None,
                    right: Some(DiffCell {
                        line,
                        text: text.clone(),
                        inline: Vec::new(),
                    }),
                });
            }
            let new_len = diff.new_lines.len();
            diff.rows.extend(new_rows);
            if old_len > 0 || new_len > 0 {
                diff.hunks.push(DiffHunk {
                    old_range: 0..old_len,
                    new_range: 0..new_len,
                    row_range: 0..diff.rows.len(),
                });
            }
            return diff;
        }
        let text_diff = TextDiff::configure()
            .algorithm(Algorithm::Myers)
            .timeout(DIFF_TIMEOUT)
            .diff_lines(old, new);
        let mut row_index = 0usize;
        let mut current_hunk: Option<DiffHunk> = None;
        for op in text_diff.ops() {
            let (tag, old_range, new_range) = op.as_tag_tuple();
            if tag == similar::DiffTag::Equal {
                if let Some(hunk) = current_hunk.take() {
                    if hunk.row_range.end > hunk.row_range.start {
                        diff.hunks.push(hunk);
                    }
                }
                for offset in 0..old_range.len() {
                    let old_line = old_range.start + offset;
                    let new_line = new_range.start + offset;
                    let old_text = diff
                        .old_lines
                        .get(old_line)
                        .cloned()
                        .unwrap_or_default();
                    let new_text = diff
                        .new_lines
                        .get(new_line)
                        .cloned()
                        .unwrap_or_default();
                    diff.rows.push(DiffRow {
                        kind: DiffRowKind::Equal,
                        left: Some(DiffCell {
                            line: old_line,
                            text: old_text,
                            inline: Vec::new(),
                        }),
                        right: Some(DiffCell {
                            line: new_line,
                            text: new_text,
                            inline: Vec::new(),
                        }),
                    });
                    row_index += 1;
                }
                continue;
            }
            let row_start = row_index;
            let mut push_row = |kind: DiffRowKind, left: Option<DiffCell>, right: Option<DiffCell>| {
                diff.rows.push(DiffRow { kind, left, right });
                row_index += 1;
            };
            match tag {
                similar::DiffTag::Delete => {
                    for old_line in old_range.clone() {
                        let text = diff
                            .old_lines
                            .get(old_line)
                            .cloned()
                            .unwrap_or_default();
                        push_row(
                            DiffRowKind::Removed,
                            Some(DiffCell {
                                line: old_line,
                                text,
                                inline: Vec::new(),
                            }),
                            None,
                        );
                    }
                }
                similar::DiffTag::Insert => {
                    for new_line in new_range.clone() {
                        let text = diff
                            .new_lines
                            .get(new_line)
                            .cloned()
                            .unwrap_or_default();
                        push_row(
                            DiffRowKind::Added,
                            None,
                            Some(DiffCell {
                                line: new_line,
                                text,
                                inline: Vec::new(),
                            }),
                        );
                    }
                }
                similar::DiffTag::Replace => {
                    let paired = old_range.len().min(new_range.len());
                    for offset in 0..paired {
                        let old_line = old_range.start + offset;
                        let new_line = new_range.start + offset;
                        let old_text = diff
                            .old_lines
                            .get(old_line)
                            .cloned()
                            .unwrap_or_default();
                        let new_text = diff
                            .new_lines
                            .get(new_line)
                            .cloned()
                            .unwrap_or_default();
                        let (old_inline, new_inline) =
                            inline_spans(&old_text, &new_text);
                        push_row(
                            DiffRowKind::Modified,
                            Some(DiffCell {
                                line: old_line,
                                text: old_text,
                                inline: old_inline,
                            }),
                            Some(DiffCell {
                                line: new_line,
                                text: new_text,
                                inline: new_inline,
                            }),
                        );
                    }
                    for old_line in old_range.start + paired..old_range.end {
                        let text = diff
                            .old_lines
                            .get(old_line)
                            .cloned()
                            .unwrap_or_default();
                        push_row(
                            DiffRowKind::Removed,
                            Some(DiffCell {
                                line: old_line,
                                text,
                                inline: Vec::new(),
                            }),
                            None,
                        );
                    }
                    for new_line in new_range.start + paired..new_range.end {
                        let text = diff
                            .new_lines
                            .get(new_line)
                            .cloned()
                            .unwrap_or_default();
                        push_row(
                            DiffRowKind::Added,
                            None,
                            Some(DiffCell {
                                line: new_line,
                                text,
                                inline: Vec::new(),
                            }),
                        );
                    }
                }
                similar::DiffTag::Equal => unreachable!(),
            }
            match current_hunk.as_mut() {
                Some(hunk) => {
                    hunk.old_range.end = old_range.end;
                    hunk.new_range.end = new_range.end;
                    hunk.row_range.end = row_index;
                }
                None => {
                    current_hunk = Some(DiffHunk {
                        old_range,
                        new_range,
                        row_range: row_start..row_index,
                    });
                }
            }
        }
        if let Some(hunk) = current_hunk.take() {
            if hunk.row_range.end > hunk.row_range.start {
                diff.hunks.push(hunk);
            }
        }
        diff
    }

    pub fn old_text(&self) -> String {
        join_lines(&self.old_lines, self.old_trailing_newline)
    }

    pub fn new_text(&self) -> String {
        join_lines(&self.new_lines, self.new_trailing_newline)
    }

    pub fn old_line_count(&self) -> usize {
        self.old_lines.len()
    }

    pub fn new_line_count(&self) -> usize {
        self.new_lines.len()
    }

    pub fn is_identical(&self) -> bool {
        self.hunks.is_empty() && !self.truncated
    }

    /// Apply a hunk from the left/old side into the right/new document.
    pub fn accept_hunk_into_right(&self, hunk_index: usize) -> Option<String> {
        let hunk = self.hunks.get(hunk_index)?;
        Some(splice_lines(
            &self.new_lines,
            self.new_trailing_newline,
            hunk.new_range.clone(),
            &self.old_lines,
            hunk.old_range.clone(),
            self.old_trailing_newline,
        ))
    }

    /// Apply a hunk from the right/new side into the left/old document.
    pub fn accept_hunk_into_left(&self, hunk_index: usize) -> Option<String> {
        let hunk = self.hunks.get(hunk_index)?;
        Some(splice_lines(
            &self.old_lines,
            self.old_trailing_newline,
            hunk.old_range.clone(),
            &self.new_lines,
            hunk.new_range.clone(),
            self.new_trailing_newline,
        ))
    }

    /// Revert a hunk in the right/new document back to the left/old side.
    /// This is the same splice as accepting the left side into the right side
    /// and exists as a named operation for callers/UI clarity.
    pub fn revert_hunk_in_right(&self, hunk_index: usize) -> Option<String> {
        self.accept_hunk_into_right(hunk_index)
    }

    /// Build a unified-diff patch for a single hunk with `context` unchanged
    /// lines on each side. `old_label`/`new_label` are written verbatim in
    /// the `---`/`+++` headers; pass `/dev/null` for added or deleted files.
    /// This is used for Git partial staging, where the patch is applied to
    /// the index rather than to a working-tree file.
    pub fn hunk_patch(
        &self,
        hunk_index: usize,
        old_label: &str,
        new_label: &str,
        context: usize,
    ) -> Option<String> {
        let hunk = self.hunks.get(hunk_index)?;
        let mut start_row = hunk.row_range.start.min(self.rows.len());
        let mut remaining = context;
        while start_row > 0 && remaining > 0 {
            if self.rows[start_row - 1].kind != DiffRowKind::Equal {
                break;
            }
            start_row -= 1;
            remaining -= 1;
        }
        let mut end_row = hunk.row_range.end.min(self.rows.len());
        let mut remaining = context;
        while end_row < self.rows.len() && remaining > 0 {
            if self.rows[end_row].kind != DiffRowKind::Equal {
                break;
            }
            end_row += 1;
            remaining -= 1;
        }
        let rows = &self.rows[start_row..end_row];
        let old_start = rows
            .iter()
            .find_map(|row| row.left.as_ref().map(|cell| cell.line))
            .unwrap_or(hunk.old_range.start);
        let new_start = rows
            .iter()
            .find_map(|row| row.right.as_ref().map(|cell| cell.line))
            .unwrap_or(hunk.new_range.start);
        let old_len = rows.iter().filter(|row| row.left.is_some()).count();
        let new_len = rows.iter().filter(|row| row.right.is_some()).count();
        let old_header_start = if old_len == 0 {
            old_start
        } else {
            old_start + 1
        };
        let new_header_start = if new_len == 0 {
            new_start
        } else {
            new_start + 1
        };
        let old_path = old_label.strip_prefix("a/").unwrap_or(old_label);
        let new_path = new_label.strip_prefix("b/").unwrap_or(new_label);
        let header_old = if old_label == "/dev/null" {
            new_path
        } else {
            old_path
        };
        let header_new = if new_label == "/dev/null" {
            old_path
        } else {
            new_path
        };
        let mut patch = String::new();
        patch.push_str(&format!("diff --git a/{header_old} b/{header_new}\n"));
        if old_label == "/dev/null" {
            patch.push_str("new file mode 100644\n");
        }
        if new_label == "/dev/null" {
            patch.push_str("deleted file mode 100644\n");
        }
        patch.push_str(&format!("--- {old_label}\n+++ {new_label}\n"));
        patch.push_str(&format!(
            "@@ -{old_header_start},{old_len} +{new_header_start},{new_len} @@\n"
        ));
        let old_last_no_newline = !self.old_trailing_newline && self.old_lines.len() > 0;
        let new_last_no_newline = !self.new_trailing_newline && self.new_lines.len() > 0;
        for row in rows {
            match row.kind {
                DiffRowKind::Equal => {
                    if let Some(cell) = row.left.as_ref().or(row.right.as_ref()) {
                        patch.push(' ');
                        patch.push_str(&cell.text);
                        patch.push('\n');
                        let old_end = row
                            .left
                            .as_ref()
                            .is_some_and(|c| c.line + 1 == self.old_lines.len());
                        let new_end = row
                            .right
                            .as_ref()
                            .is_some_and(|c| c.line + 1 == self.new_lines.len());
                        if (old_end && old_last_no_newline)
                            || (new_end && new_last_no_newline)
                        {
                            patch.push_str("\\ No newline at end of file\n");
                        }
                    }
                }
                DiffRowKind::Modified => {
                    if let Some(left) = row.left.as_ref() {
                        patch.push('-');
                        patch.push_str(&left.text);
                        patch.push('\n');
                        if left.line + 1 == self.old_lines.len() && old_last_no_newline {
                            patch.push_str("\\ No newline at end of file\n");
                        }
                    }
                    if let Some(right) = row.right.as_ref() {
                        patch.push('+');
                        patch.push_str(&right.text);
                        patch.push('\n');
                        if right.line + 1 == self.new_lines.len() && new_last_no_newline {
                            patch.push_str("\\ No newline at end of file\n");
                        }
                    }
                }
                DiffRowKind::Removed => {
                    if let Some(left) = row.left.as_ref() {
                        patch.push('-');
                        patch.push_str(&left.text);
                        patch.push('\n');
                        if left.line + 1 == self.old_lines.len() && old_last_no_newline {
                            patch.push_str("\\ No newline at end of file\n");
                        }
                    }
                }
                DiffRowKind::Added => {
                    if let Some(right) = row.right.as_ref() {
                        patch.push('+');
                        patch.push_str(&right.text);
                        patch.push('\n');
                        if right.line + 1 == self.new_lines.len() && new_last_no_newline {
                            patch.push_str("\\ No newline at end of file\n");
                        }
                    }
                }
            }
        }
        Some(patch)
    }
}

fn split_lines(text: &str) -> (Vec<String>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    let trailing_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
        .collect();
    if trailing_newline {
        lines.pop();
    }
    (lines, trailing_newline)
}

fn join_lines(lines: &[String], trailing_newline: bool) -> String {
    let mut out = lines.join("\n");
    if trailing_newline && !lines.is_empty() {
        out.push('\n');
    }
    out
}

fn splice_lines(
    target_lines: &[String],
    target_trailing: bool,
    target_range: Range<usize>,
    source_lines: &[String],
    source_range: Range<usize>,
    source_trailing: bool,
) -> String {
    let start = target_range.start.min(target_lines.len());
    let end = target_range.end.min(target_lines.len()).max(start);
    let source_start = source_range.start.min(source_lines.len());
    let source_end = source_range.end.min(source_lines.len()).max(source_start);
    let mut lines = Vec::with_capacity(
        start + (source_end - source_start) + target_lines.len().saturating_sub(end),
    );
    lines.extend(target_lines[..start].iter().cloned());
    lines.extend(source_lines[source_start..source_end].iter().cloned());
    lines.extend(target_lines[end..].iter().cloned());
    let trailing = if end == target_lines.len() && source_end == source_lines.len() {
        source_trailing
    } else {
        target_trailing
    };
    join_lines(&lines, trailing)
}

/// Character-column spans that changed between two paired lines.
pub fn inline_spans(old: &str, new: &str) -> (Vec<InlineSpan>, Vec<InlineSpan>) {
    let diff = TextDiff::configure()
        .algorithm(Algorithm::Myers)
        .diff_chars(old, new);
    let mut old_spans = Vec::new();
    let mut new_spans = Vec::new();
    for op in diff.ops() {
        let (tag, old_range, new_range) = op.as_tag_tuple();
        if tag == similar::DiffTag::Delete || tag == similar::DiffTag::Replace {
            push_span(&mut old_spans, old_range.start, old_range.end);
        }
        if tag == similar::DiffTag::Insert || tag == similar::DiffTag::Replace {
            push_span(&mut new_spans, new_range.start, new_range.end);
        }
    }
    (old_spans, new_spans)
}

fn push_span(spans: &mut Vec<InlineSpan>, start: usize, end: usize) {
    if end <= start {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if last.end >= start {
            last.end = last.end.max(end);
            return;
        }
    }
    spans.push(InlineSpan { start, end });
}

/// How a merge segment is resolved in the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeSegmentKind {
    Unchanged,
    Current,
    Incoming,
    Both,
    Conflict,
}

/// User choice for one conflict region.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MergeChoice {
    #[default]
    Unresolved,
    Current,
    Incoming,
    Both,
    Base,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeSegment {
    pub kind: MergeSegmentKind,
    pub base_range: Range<usize>,
    pub current_range: Range<usize>,
    pub incoming_range: Range<usize>,
    pub base_text: String,
    pub current_text: String,
    pub incoming_text: String,
    /// Index into the conflict list when `kind == Conflict`.
    pub conflict_index: Option<usize>,
}

impl MergeSegment {
    pub fn is_conflict(&self) -> bool {
        self.kind == MergeSegmentKind::Conflict
    }
}

#[derive(Clone, Debug)]
pub struct MergeDocument {
    pub segments: Vec<MergeSegment>,
    pub conflict_count: usize,
    choices: Vec<MergeChoice>,
    pub truncated: bool,
}

impl MergeDocument {
    pub fn new(base: &str, current: &str, incoming: &str) -> Self {
        let base_lines = split_lines_keep_newlines(base);
        let current_lines = split_lines_keep_newlines(current);
        let incoming_lines = split_lines_keep_newlines(incoming);
        if base_lines
            .len()
            .saturating_add(current_lines.len())
            .saturating_add(incoming_lines.len())
            > MAX_DIFF_TOTAL_LINES
        {
            let segment = MergeSegment {
                kind: MergeSegmentKind::Conflict,
                base_range: 0..base_lines.len(),
                current_range: 0..current_lines.len(),
                incoming_range: 0..incoming_lines.len(),
                base_text: base.to_string(),
                current_text: current.to_string(),
                incoming_text: incoming.to_string(),
                conflict_index: Some(0),
            };
            return Self {
                segments: vec![segment],
                conflict_count: 1,
                choices: vec![MergeChoice::Unresolved],
                truncated: true,
            };
        }
        let merge = TextMerge::configure()
            .algorithm(Algorithm::Myers)
            .merge_lines(base, current, incoming);
        let mut segments = Vec::new();
        let mut conflict_count = 0usize;
        for region in merge.regions() {
            let kind = match region.resolution() {
                SimilarMergeResolution::Unchanged => MergeSegmentKind::Unchanged,
                SimilarMergeResolution::Ours => MergeSegmentKind::Current,
                SimilarMergeResolution::Theirs => MergeSegmentKind::Incoming,
                SimilarMergeResolution::Both => MergeSegmentKind::Both,
                SimilarMergeResolution::Conflict => MergeSegmentKind::Conflict,
                _ => MergeSegmentKind::Conflict,
            };
            let conflict_index = if kind == MergeSegmentKind::Conflict {
                let idx = conflict_count;
                conflict_count += 1;
                Some(idx)
            } else {
                None
            };
            let base_range = region.base_range();
            let current_range = region.ours_range();
            let incoming_range = region.theirs_range();
            segments.push(MergeSegment {
                kind,
                base_text: slice_lines(&base_lines, &base_range),
                current_text: slice_lines(&current_lines, &current_range),
                incoming_text: slice_lines(&incoming_lines, &incoming_range),
                base_range,
                current_range,
                incoming_range,
                conflict_index,
            });
        }
        Self {
            segments,
            conflict_count,
            choices: vec![MergeChoice::Unresolved; conflict_count],
            truncated: false,
        }
    }

    pub fn has_conflicts(&self) -> bool {
        self.conflict_count > 0
    }

    pub fn unresolved_conflicts(&self) -> usize {
        self.choices
            .iter()
            .filter(|choice| **choice == MergeChoice::Unresolved)
            .count()
    }

    pub fn choice(&self, conflict_index: usize) -> MergeChoice {
        self.choices
            .get(conflict_index)
            .copied()
            .unwrap_or(MergeChoice::Unresolved)
    }

    pub fn set_choice(&mut self, conflict_index: usize, choice: MergeChoice) -> bool {
        let Some(slot) = self.choices.get_mut(conflict_index) else {
            return false;
        };
        *slot = choice;
        true
    }

    /// Resolve all conflicts: `None` marks each as unresolved; otherwise the
    /// provided choice is applied to every conflict.
    pub fn resolve_all(&mut self, choice: Option<MergeChoice>) {
        let value = choice.unwrap_or(MergeChoice::Unresolved);
        for slot in &mut self.choices {
            *slot = value;
        }
    }

    /// Merge the segments using the current conflict choices. Unresolved
    /// conflicts are rendered with standard conflict markers.
    pub fn resolved_text(&self) -> String {
        let mut out = String::new();
        let mut at_line_start = true;
        for segment in &self.segments {
            match segment.kind {
                MergeSegmentKind::Unchanged | MergeSegmentKind::Current => {
                    bounded_push(&mut out, &segment.current_text, &mut at_line_start);
                }
                MergeSegmentKind::Incoming => {
                    bounded_push(&mut out, &segment.incoming_text, &mut at_line_start);
                }
                MergeSegmentKind::Both => {
                    if segment.current_text == segment.incoming_text {
                        bounded_push(&mut out, &segment.current_text, &mut at_line_start);
                    } else {
                        bounded_push(&mut out, &segment.current_text, &mut at_line_start);
                        if !at_line_start && !segment.incoming_text.is_empty() {
                            out.push('\n');
                            at_line_start = true;
                        }
                        bounded_push(&mut out, &segment.incoming_text, &mut at_line_start);
                    }
                }
                MergeSegmentKind::Conflict => {
                    let choice = segment
                        .conflict_index
                        .map(|idx| self.choice(idx))
                        .unwrap_or(MergeChoice::Unresolved);
                    match choice {
                        MergeChoice::Current => {
                            bounded_push(&mut out, &segment.current_text, &mut at_line_start);
                        }
                        MergeChoice::Incoming => {
                            bounded_push(&mut out, &segment.incoming_text, &mut at_line_start);
                        }
                        MergeChoice::Both => {
                            bounded_push(&mut out, &segment.current_text, &mut at_line_start);
                            if !at_line_start && !segment.incoming_text.is_empty() {
                                out.push('\n');
                                at_line_start = true;
                            }
                            bounded_push(&mut out, &segment.incoming_text, &mut at_line_start);
                        }
                        MergeChoice::Base => {
                            bounded_push(&mut out, &segment.base_text, &mut at_line_start);
                        }
                        MergeChoice::Unresolved => {
                            if !at_line_start {
                                out.push('\n');
                            }
                            out.push_str("<<<<<<< current\n");
                            at_line_start = true;
                            bounded_push(&mut out, &segment.current_text, &mut at_line_start);
                            if !at_line_start {
                                out.push('\n');
                                at_line_start = true;
                            }
                            out.push_str("=======\n");
                            bounded_push(&mut out, &segment.incoming_text, &mut at_line_start);
                            if !at_line_start {
                                out.push('\n');
                                at_line_start = true;
                            }
                            out.push_str(">>>>>>> incoming\n");
                        }
                    }
                }
            }
        }
        out
    }
}

fn split_lines_keep_newlines(text: &str) -> Vec<String> {
    text.split_inclusive('\n').map(str::to_string).collect()
}

fn slice_lines(lines: &[String], range: &Range<usize>) -> String {
    let start = range.start.min(lines.len());
    let end = range.end.min(lines.len()).max(start);
    let mut out = String::new();
    for line in &lines[start..end] {
        out.push_str(line);
    }
    out
}

fn bounded_push(out: &mut String, text: &str, at_line_start: &mut bool) {
    if text.is_empty() {
        return;
    }
    out.push_str(text);
    *at_line_start = text.ends_with('\n');
}

/// Shared mapping from `ChangeTag` for callers that want unified-line output.
pub fn change_tag_symbol(tag: ChangeTag) -> char {
    match tag {
        ChangeTag::Equal => ' ',
        ChangeTag::Delete => '-',
        ChangeTag::Insert => '+',
    }
}

/// Number of changed lines represented by a raw op, useful for diagnostics.
pub fn diff_op_changed_lines(op: &DiffOp) -> usize {
    let (tag, old, new) = op.as_tag_tuple();
    match tag {
        similar::DiffTag::Equal => 0,
        similar::DiffTag::Delete => old.len(),
        similar::DiffTag::Insert => new.len(),
        similar::DiffTag::Replace => old.len().max(new.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_diff_builds_rows_hunks_and_inline_spans() {
        let old = "alpha\nbeta\ngamma\ndelta\n";
        let new = "alpha\nbeta changed\ngamma\nepsilon\ndelta\n";
        let diff = LineDiff::from_texts(old, new);
        assert!(!diff.is_identical());
        assert_eq!(diff.hunks.len(), 2);
        assert_eq!(diff.rows.len(), 5);

        let modified = diff
            .rows
            .iter()
            .find(|row| row.kind == DiffRowKind::Modified)
            .expect("modified row");
        let left = modified.left.as_ref().unwrap();
        let right = modified.right.as_ref().unwrap();
        assert_eq!(left.text, "beta");
        assert_eq!(right.text, "beta changed");
        assert!(!right.inline.is_empty());
        assert_eq!(&right.text[right.inline[0].start..right.inline[0].end], " changed");
        assert!(left.inline.is_empty() || left.inline[0].end - left.inline[0].start <= 1);

        let added = diff
            .rows
            .iter()
            .find(|row| row.kind == DiffRowKind::Added)
            .expect("added row");
        assert_eq!(added.right.as_ref().unwrap().text, "epsilon");

        let hunk = &diff.hunks[0];
        assert_eq!(hunk.old_range, 1..2);
        assert_eq!(hunk.new_range, 1..2);
    }

    #[test]
    fn accept_and_revert_hunks_splice_the_target_side() {
        let old = "one\ntwo\nthree\n";
        let new = "one\nTWO\nthree\nfour\n";
        let diff = LineDiff::from_texts(old, new);
        assert_eq!(diff.hunks.len(), 2);

        let right = diff.accept_hunk_into_right(0).unwrap();
        assert_eq!(right, "one\ntwo\nthree\nfour\n");
        let right = diff.revert_hunk_in_right(1).unwrap();
        assert_eq!(right, "one\nTWO\nthree\n");
        let left = diff.accept_hunk_into_left(1).unwrap();
        assert_eq!(left, "one\ntwo\nthree\nfour\n");
    }

    #[test]
    fn line_diff_handles_empty_and_trailing_newline_variants() {
        let diff = LineDiff::from_texts("", "a\nb\n");
        assert_eq!(diff.rows.len(), 2);
        assert_eq!(diff.hunks.len(), 1);
        assert_eq!(diff.accept_hunk_into_right(0).unwrap(), "");

        let diff = LineDiff::from_texts("a", "a\n");
        assert_eq!(diff.hunks.len(), 1);
        assert_eq!(diff.accept_hunk_into_right(0).unwrap(), "a");
    }

    #[test]
    fn hunk_patch_formats_unified_diff_with_context_and_new_files() {
        let old = "one\ntwo\nthree\nfour\nfive\n";
        let new = "one\nTWO\nthree\nfour\nFIVE\n";
        let diff = LineDiff::from_texts(old, new);
        assert_eq!(diff.hunks.len(), 2);
        let patch = diff.hunk_patch(0, "a/f.txt", "b/f.txt", 1).unwrap();
        assert!(patch.contains("--- a/f.txt\n+++ b/f.txt\n"), "{patch}");
        assert!(
            patch.contains("@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n"),
            "{patch}"
        );
        let patch = diff.hunk_patch(1, "a/f.txt", "b/f.txt", 1).unwrap();
        assert!(
            patch.contains("@@ -4,2 +4,2 @@\n four\n-five\n+FIVE\n"),
            "{patch}"
        );

        let added = LineDiff::from_texts("", "a\nb\n");
        let patch = added.hunk_patch(0, "/dev/null", "b/new.txt", 3).unwrap();
        assert!(patch.contains("new file mode 100644\n"), "{patch}");
        assert!(
            patch.contains("--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+a\n+b\n"),
            "{patch}"
        );

        let no_newline = LineDiff::from_texts("a", "b");
        let patch = no_newline.hunk_patch(0, "a/f.txt", "b/f.txt", 0).unwrap();
        assert!(patch.contains("-a\n\\ No newline at end of file\n"), "{patch}");
        assert!(patch.contains("+b\n\\ No newline at end of file\n"), "{patch}");
    }

    #[test]
    fn three_way_merge_combines_non_overlapping_edits() {
        let base = "one\ntwo\nthree\nfour\n";
        let current = "ONE\ntwo\nthree\nfour\n";
        let incoming = "one\ntwo\nthree\nFOUR\n";
        let merge = MergeDocument::new(base, current, incoming);
        assert!(!merge.has_conflicts());
        assert_eq!(merge.resolved_text(), "ONE\ntwo\nthree\nFOUR\n");
        assert!(merge
            .segments
            .iter()
            .any(|segment| segment.kind == MergeSegmentKind::Current));
        assert!(merge
            .segments
            .iter()
            .any(|segment| segment.kind == MergeSegmentKind::Incoming));
    }

    #[test]
    fn three_way_merge_tracks_and_resolves_conflicts() {
        let base = "value = 1\nkeep\n";
        let current = "value = 2\nkeep\n";
        let incoming = "value = 3\nkeep\n";
        let mut merge = MergeDocument::new(base, current, incoming);
        assert!(merge.has_conflicts());
        assert_eq!(merge.conflict_count, 1);
        assert_eq!(merge.unresolved_conflicts(), 1);
        let unresolved = merge.resolved_text();
        assert!(unresolved.contains("<<<<<<< current\nvalue = 2\n"));
        assert!(unresolved.contains("=======\nvalue = 3\n>>>>>>> incoming\n"));

        assert!(merge.set_choice(0, MergeChoice::Incoming));
        assert_eq!(merge.unresolved_conflicts(), 0);
        assert_eq!(merge.resolved_text(), "value = 3\nkeep\n");

        merge.set_choice(0, MergeChoice::Both);
        assert_eq!(merge.resolved_text(), "value = 2\nvalue = 3\nkeep\n");

        merge.set_choice(0, MergeChoice::Base);
        assert_eq!(merge.resolved_text(), "value = 1\nkeep\n");

        merge.resolve_all(Some(MergeChoice::Current));
        assert_eq!(merge.resolved_text(), "value = 2\nkeep\n");
    }
}
