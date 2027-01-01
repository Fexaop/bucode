//! Sticky-scroll scope index derived from fold ranges.
//!
//! The workbench already computes nested fold ranges for the active document
//! (brace/indentation detection plus LSP/extension/manual ranges). Sticky
//! scroll reuses those ranges instead of scanning the document again: a small
//! parent-linked index is built once per fold-range change, then each frame
//! queries the enclosing chain for the first visible line in O(log n + depth).

/// Default `editor.stickyScroll.maxLineCount` matching VS Code.
pub const DEFAULT_MAX_LINE_COUNT: usize = 5;
/// Hard cap for sticky rows rendered in one frame.
pub const MAX_LINE_COUNT: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StickyRange {
    start: usize,
    end: usize,
    parent: Option<usize>,
}

/// Precomputed nesting tree for a document's fold ranges. Fold ranges are
/// expected in ascending start-line order with unique starts (the shape
/// produced by `merge_fold_ranges` / `detect_folds`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StickyScopeIndex {
    ranges: Vec<StickyRange>,
}

impl StickyScopeIndex {
    pub fn build(fold_ranges: &[(usize, usize)]) -> Self {
        let mut ranges: Vec<StickyRange> = Vec::with_capacity(fold_ranges.len());
        let mut stack: Vec<usize> = Vec::new();
        for &(start, end) in fold_ranges {
            if end <= start {
                continue;
            }
            while let Some(&top) = stack.last() {
                if ranges[top].end >= end {
                    break;
                }
                stack.pop();
            }
            let parent = stack.last().copied();
            let index = ranges.len();
            ranges.push(StickyRange { start, end, parent });
            stack.push(index);
        }
        Self { ranges }
    }

    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Sticky header line numbers for a viewport whose first visible logical
    /// line is `first_line`, ordered outermost to innermost. Headers already
    /// visible at the top of the viewport are excluded, and at most
    /// `max_lines` innermost scopes are returned.
    pub fn sticky_lines(&self, first_line: usize, max_lines: usize) -> Vec<usize> {
        if max_lines == 0 || first_line == 0 || self.ranges.is_empty() {
            return Vec::new();
        }
        // Any containing scope must start strictly before the first visible
        // line (its header is already on screen if start == first_line).
        let cursor = self.ranges.partition_point(|r| r.start < first_line);
        if cursor == 0 {
            return Vec::new();
        }
        let mut idx = cursor - 1;
        // The latest range that started before `first_line` may be a finished
        // sibling; walk up to the enclosing range that actually covers the
        // line. Crossing provider ranges are treated as siblings, so an
        // earlier overlapping range is not followed.
        loop {
            let range = &self.ranges[idx];
            if range.end >= first_line {
                break;
            }
            match range.parent {
                Some(parent) => idx = parent,
                None => return Vec::new(),
            }
        }
        let mut lines: Vec<usize> = Vec::with_capacity(max_lines.min(8));
        loop {
            let range = &self.ranges[idx];
            lines.push(range.start);
            if lines.len() >= max_lines {
                break;
            }
            match range.parent {
                Some(parent) => idx = parent,
                None => break,
            }
        }
        lines.reverse();
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_enclosing_chain_outermost_to_innermost() {
        let index = StickyScopeIndex::build(&[(0, 10), (2, 5), (6, 9)]);
        assert_eq!(index.len(), 3);
        assert_eq!(index.sticky_lines(0, 5), Vec::<usize>::new());
        assert_eq!(index.sticky_lines(1, 5), vec![0]);
        assert_eq!(index.sticky_lines(4, 5), vec![0, 2]);
        assert_eq!(index.sticky_lines(5, 5), vec![0, 2]);
        // Line 6 is the header of the inner scope, already visible at top.
        assert_eq!(index.sticky_lines(6, 5), vec![0]);
        assert_eq!(index.sticky_lines(7, 5), vec![0, 6]);
        assert_eq!(index.sticky_lines(9, 5), vec![0, 6]);
        assert_eq!(index.sticky_lines(10, 5), vec![0]);
        assert_eq!(index.sticky_lines(11, 5), Vec::<usize>::new());
    }

    #[test]
    fn caps_to_innermost_scopes_and_honors_zero() {
        let index = StickyScopeIndex::build(&[(0, 20), (2, 20), (4, 20), (6, 8)]);
        assert_eq!(index.sticky_lines(7, 0), Vec::<usize>::new());
        assert_eq!(index.sticky_lines(7, 2), vec![4, 6]);
        assert_eq!(index.sticky_lines(7, 5), vec![0, 2, 4, 6]);
    }

    #[test]
    fn ignores_empty_and_crossing_ranges() {
        let index = StickyScopeIndex::build(&[(0, 0), (1, 4), (2, 8), (5, 6)]);
        // The crossing range (2, 8) is a sibling of (1, 4), so the later
        // opened range wins on the overlap; line 5 is its header and excluded.
        assert_eq!(index.sticky_lines(2, 5), vec![1]);
        assert_eq!(index.sticky_lines(3, 5), vec![2]);
        assert_eq!(index.sticky_lines(5, 5), vec![2]);
        assert_eq!(index.sticky_lines(6, 5), vec![2, 5]);
    }
}
