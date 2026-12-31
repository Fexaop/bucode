//! Line-level quick-diff markers for the editor gutter.
//!
//! Uses the same `similar` Myers diff engine as the diff editor, but reduces
//! the result to one optional marker per working-tree line so the viewport
//! renders a bounded lookup per visible row instead of keeping diff rows.

use std::time::Duration;

use similar::{Algorithm, DiffTag, TextDiff};

/// Hard cap on the combined line count of baseline + working text. Larger
/// documents skip gutter decorations rather than stalling a worker.
pub const MAX_QUICK_DIFF_LINES: usize = 200_000;
const DIFF_TIMEOUT: Duration = Duration::from_millis(750);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffMarker {
    Added,
    Modified,
    Deleted,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuickDiff {
    /// Marker for each zero-based working-tree line.
    pub markers: Vec<Option<DiffMarker>>,
    pub truncated: bool,
}

impl QuickDiff {
    pub fn marker(&self, line: usize) -> Option<DiffMarker> {
        self.markers.get(line).copied().flatten()
    }

    pub fn is_empty(&self) -> bool {
        self.markers.iter().all(Option::is_none)
    }
}

/// Compute gutter markers comparing `baseline` (the committed file) with the
/// current working buffer.
pub fn compute_quick_diff(baseline: &str, current: &str) -> QuickDiff {
    let current_line_count = current.split('\n').count().max(1);
    let baseline_line_count = baseline.split('\n').count().max(1);
    if current_line_count.saturating_add(baseline_line_count) > MAX_QUICK_DIFF_LINES {
        return QuickDiff {
            markers: Vec::new(),
            truncated: true,
        };
    }
    let diff = TextDiff::configure()
        .algorithm(Algorithm::Myers)
        .timeout(DIFF_TIMEOUT)
        .diff_lines(baseline, current);
    let mut markers = vec![None; current_line_count];
    for op in diff.ops() {
        let (tag, old_range, new_range) = op.as_tag_tuple();
        match tag {
            DiffTag::Equal => {}
            DiffTag::Insert => {
                for line in new_range {
                    if let Some(slot) = markers.get_mut(line) {
                        *slot = Some(DiffMarker::Added);
                    }
                }
            }
            DiffTag::Delete => {
                let at = new_range.start.min(current_line_count.saturating_sub(1));
                if let Some(slot) = markers.get_mut(at) {
                    if slot.is_none() {
                        *slot = Some(DiffMarker::Deleted);
                    }
                }
            }
            DiffTag::Replace => {
                for line in new_range.clone() {
                    if let Some(slot) = markers.get_mut(line) {
                        *slot = Some(DiffMarker::Modified);
                    }
                }
                // A replacement that removed more lines than it added keeps a
                // deletion marker at the boundary after the replacement.
                if old_range.len() > new_range.len() {
                    let at = new_range.end.min(current_line_count.saturating_sub(1));
                    if let Some(slot) = markers.get_mut(at) {
                        if slot.is_none() {
                            *slot = Some(DiffMarker::Deleted);
                        }
                    }
                }
            }
        }
    }
    QuickDiff {
        markers,
        truncated: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_text_has_no_markers() {
        let diff = compute_quick_diff("one\ntwo\n", "one\ntwo\n");
        assert!(diff.is_empty());
        assert!(!diff.truncated);
    }

    #[test]
    fn marks_inserted_modified_and_deleted_lines() {
        let baseline = "one\ntwo\nthree\nfour\n";
        let current = "one\nTWO\nthree\ninserted\nfour\n";
        let diff = compute_quick_diff(baseline, current);
        assert_eq!(diff.marker(0), None);
        assert_eq!(diff.marker(1), Some(DiffMarker::Modified));
        assert_eq!(diff.marker(2), None);
        assert_eq!(diff.marker(3), Some(DiffMarker::Added));
        assert_eq!(diff.marker(4), None);
    }

    #[test]
    fn deletion_marks_the_boundary_line_and_truncates_large_inputs() {
        let diff = compute_quick_diff("a\nb\nc\n", "a\nc\n");
        assert_eq!(diff.marker(0), None);
        assert_eq!(diff.marker(1), Some(DiffMarker::Deleted));

        let huge_a = "x\n".repeat(MAX_QUICK_DIFF_LINES / 2 + 1);
        let huge_b = "y\n".repeat(MAX_QUICK_DIFF_LINES / 2 + 1);
        let diff = compute_quick_diff(&huge_a, &huge_b);
        assert!(diff.truncated);
        assert!(diff.is_empty());
    }
}
