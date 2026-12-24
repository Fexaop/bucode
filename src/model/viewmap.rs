//! Horizontal word-wrap layout: maps logical lines to one or more display rows.
//!
//! Wrap width is measured in display columns (tabs expand to 4-column stops).
//! A line always occupies at least one row; tabs that alone fill a row are
//! placed on their own row. Cursor and click mapping go through this module so
//! wrapped lines behave like the unwrapped editor.
//!
//! Files larger than `MAX_WRAP_LINES` are not wrapped by the workbench (fast
//! path: one row per line) to keep large-file scrolling cheap.

use crate::model::document::{Position, TAB_WIDTH, TextDocument, display_col, raw_col_for_display};

pub const MAX_WRAP_LINES: usize = 50_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WrapRow {
    pub line: usize,
    pub start_col: usize,
    /// Exclusive raw character column.
    pub end_col: usize,
    /// True for the first row of its logical line.
    pub first: bool,
}

#[derive(Clone, Debug, Default)]
pub struct WrapLayout {
    pub wrap_cols: usize,
    rows: Vec<WrapRow>,
    /// `line_first_row[i]..line_first_row[i + 1]` are the rows of line `i`.
    line_first_row: Vec<usize>,
}

impl WrapLayout {
    pub fn build(doc: &TextDocument, wrap_cols: usize) -> WrapLayout {
        let wrap_cols = wrap_cols.max(1);
        let line_count = doc.line_count();
        let mut rows: Vec<WrapRow> = Vec::with_capacity(line_count);
        let mut line_first_row: Vec<usize> = Vec::with_capacity(line_count + 1);
        for i in 0..line_count {
            line_first_row.push(rows.len());
            let line = doc.line(i);
            let chars: Vec<char> = line.chars().collect();
            if chars.is_empty() {
                rows.push(WrapRow {
                    line: i,
                    start_col: 0,
                    end_col: 0,
                    first: true,
                });
                continue;
            }
            let mut start = 0usize;
            let mut disp = 0usize;
            let mut first = true;
            for (idx, &ch) in chars.iter().enumerate() {
                let w = if ch == '\t' {
                    TAB_WIDTH - (disp % TAB_WIDTH)
                } else {
                    1
                };
                if disp > 0 && disp + w > wrap_cols && idx > start {
                    rows.push(WrapRow {
                        line: i,
                        start_col: start,
                        end_col: idx,
                        first,
                    });
                    first = false;
                    start = idx;
                    disp = 0;
                    let w2 = if ch == '\t' { TAB_WIDTH } else { 1 };
                    disp += w2;
                } else {
                    disp += w;
                }
            }
            if start < chars.len() || rows.len() == line_first_row[i] {
                rows.push(WrapRow {
                    line: i,
                    start_col: start,
                    end_col: chars.len(),
                    first,
                });
            }
        }
        line_first_row.push(rows.len());
        WrapLayout {
            wrap_cols,
            rows,
            line_first_row,
        }
    }

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }

    pub fn rows(&self) -> &[WrapRow] {
        &self.rows
    }

    pub fn row(&self, idx: usize) -> Option<WrapRow> {
        self.rows.get(idx).copied()
    }

    /// Rows belonging to logical line `line` (clamped to the last line).
    pub fn rows_for_line(&self, line: usize) -> std::ops::Range<usize> {
        let line_count = self.line_first_row.len().saturating_sub(1);
        if line_count == 0 {
            return 0..0;
        }
        let line = line.min(line_count - 1);
        self.line_first_row[line]..self.line_first_row[line + 1]
    }

    pub fn row_for_line_start(&self, line: usize) -> usize {
        self.rows_for_line(line).start
    }

    /// Row index and local char offset within the row for a logical position.
    /// A column at a wrap boundary belongs to the earlier row (its end).
    pub fn row_of_position(&self, line: usize, col: usize) -> Option<(usize, usize)> {
        let range = self.rows_for_line(line);
        if range.is_empty() {
            return None;
        }
        for r in range.clone() {
            let row = self.rows[r];
            if col <= row.end_col {
                return Some((r, col.saturating_sub(row.start_col)));
            }
        }
        let last = range.end - 1;
        let row = self.rows[last];
        Some((last, col.saturating_sub(row.start_col)))
    }

    /// Logical position for a click at `target_disp` display columns into row
    /// `row_idx`.
    pub fn position_at(
        &self,
        doc: &TextDocument,
        row_idx: usize,
        target_disp: usize,
    ) -> Option<Position> {
        let row = self.row(row_idx)?;
        let line = doc.line(row.line);
        let segment: String = line
            .chars()
            .skip(row.start_col)
            .take(row.end_col.saturating_sub(row.start_col))
            .collect();
        let local = raw_col_for_display(&segment, target_disp);
        Some(Position::new(row.line, row.start_col + local))
    }

    /// Display column of logical column `col` relative to the start of `row_idx`.
    pub fn line_display_col(&self, doc: &TextDocument, row_idx: usize, col: usize) -> usize {
        let Some(row) = self.row(row_idx) else {
            return 0;
        };
        if col < row.start_col {
            return 0;
        }
        let line = doc.line(row.line);
        let segment: String = line
            .chars()
            .skip(row.start_col)
            .take(row.end_col.saturating_sub(row.start_col))
            .collect();
        let local = col.saturating_sub(row.start_col).min(segment.chars().count());
        display_col(&segment, local)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> TextDocument {
        TextDocument::from_text(None, text)
    }

    #[test]
    fn wraps_long_lines_and_keeps_short_lines_single_row() {
        let d = doc("abcdefghij\n\nshort\n");
        let w = WrapLayout::build(&d, 4);
        // line 0: "abcd" "efgh" "ij"; line 1: ""; line 2: "shor" "t"; line 3: ""
        assert_eq!(w.row_count(), 3 + 1 + 2 + 1);
        let rows: Vec<_> = w.rows().to_vec();
        assert_eq!(rows[0], WrapRow { line: 0, start_col: 0, end_col: 4, first: true });
        assert_eq!(rows[1], WrapRow { line: 0, start_col: 4, end_col: 8, first: false });
        assert_eq!(rows[2], WrapRow { line: 0, start_col: 8, end_col: 10, first: false });
        assert_eq!(rows[3], WrapRow { line: 1, start_col: 0, end_col: 0, first: true });
        assert_eq!(rows[4], WrapRow { line: 2, start_col: 0, end_col: 4, first: true });
        assert_eq!(rows[5], WrapRow { line: 2, start_col: 4, end_col: 5, first: false });
        assert_eq!(rows[6].line, 3);
        assert_eq!(w.rows_for_line(2), 4..6);
        assert_eq!(w.row_for_line_start(3), 6);
    }

    #[test]
    fn tabs_and_unicode_wrap_by_display_columns() {
        // Tab at col 0 is 4 columns wide; wrap_cols=4 puts it alone on row 0.
        let d = doc("\tX\néééééé");
        let w = WrapLayout::build(&d, 4);
        let rows: Vec<_> = w.rows().to_vec();
        assert_eq!(rows[0], WrapRow { line: 0, start_col: 0, end_col: 1, first: true });
        assert_eq!(rows[1], WrapRow { line: 0, start_col: 1, end_col: 2, first: false });
        // 6 unicode chars -> 4 + 2.
        assert_eq!(rows[2], WrapRow { line: 1, start_col: 0, end_col: 4, first: true });
        assert_eq!(rows[3], WrapRow { line: 1, start_col: 4, end_col: 6, first: false });
    }

    #[test]
    fn position_row_round_trips_and_boundaries() {
        let d = doc("abcdefghij");
        let w = WrapLayout::build(&d, 4);
        // (line, col) -> row: boundary col 4 belongs to row 0 (its end).
        assert_eq!(w.row_of_position(0, 0), Some((0, 0)));
        assert_eq!(w.row_of_position(0, 4), Some((0, 4)));
        assert_eq!(w.row_of_position(0, 5), Some((1, 1)));
        assert_eq!(w.row_of_position(0, 10), Some((2, 2)));
        // Clicking at the start of row 1 maps to col 4.
        assert_eq!(w.position_at(&d, 1, 0), Some(Position::new(0, 4)));
        assert_eq!(w.position_at(&d, 2, 1), Some(Position::new(0, 9)));
        // Display column within a row.
        assert_eq!(w.line_display_col(&d, 1, 6), 2);
        assert_eq!(w.line_display_col(&d, 2, 10), 2);
    }

    #[test]
    fn clicks_past_end_clamp_to_line_end() {
        let d = doc("abc");
        let w = WrapLayout::build(&d, 10);
        assert_eq!(w.position_at(&d, 0, 400), Some(Position::new(0, 3)));
        assert_eq!(w.row_of_position(0, 99), Some((0, 99)));
        assert!(w.row(5).is_none());
        assert!(w.position_at(&d, 5, 0).is_none());
    }

    #[test]
    fn tab_continuation_display_offsets() {
        let d = doc("a\tbcdef");
        // widths: 'a'=1, tab to 4, then bcdef. wrap_cols 5 -> row0: a+tab+b (a=1,tab=3->4,b=5);
        let w = WrapLayout::build(&d, 5);
        let rows: Vec<_> = w.rows().to_vec();
        assert_eq!(rows[0], WrapRow { line: 0, start_col: 0, end_col: 3, first: true });
        assert_eq!(rows[1], WrapRow { line: 0, start_col: 3, end_col: 7, first: false });
        // Cursor at col 1 (the tab) is display col 1 in row 0; col 2 (b) = 4.
        assert_eq!(w.line_display_col(&d, 0, 1), 1);
        assert_eq!(w.line_display_col(&d, 0, 2), 4);
        // Row 1 local offsets are relative to col 3.
        assert_eq!(w.line_display_col(&d, 1, 5), 2);
    }
}
