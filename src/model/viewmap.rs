//! Horizontal word-wrap layout: maps logical lines to one or more display rows.
//!
//! Wrap width is measured in display columns (tabs expand to 4-column stops).
//! A line always occupies at least one row; tabs that alone fill a row are
//! placed on their own row. Cursor and click mapping go through this module so
//! wrapped lines behave like the unwrapped editor.
//!
//! Files larger than `MAX_WRAP_LINES` are not wrapped by the workbench (fast
//! path: one row per line) to keep large-file scrolling cheap.

use std::collections::{HashMap, HashSet};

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
    /// This line can be folded (has a fold range starting on it).
    pub foldable: bool,
    /// This line is currently folded (its hidden lines follow it).
    pub folded: bool,
}

#[derive(Clone, Debug, Default)]
pub struct WrapLayout {
    pub wrap_cols: usize,
    rows: Vec<WrapRow>,
    /// `line_first_row[i]..line_first_row[i + 1]` are the rows of line `i`.
    line_first_row: Vec<usize>,
}

impl WrapLayout {
    /// Build a layout. `wrap_cols` of `usize::MAX` (or similar) disables
    /// wrapping. Lines covered by a folded range (`folded` contains the range
    /// start) are omitted from `rows`.
    pub fn build(
        doc: &TextDocument,
        wrap_cols: usize,
        fold_ranges: &[(usize, usize)],
        folded: &HashSet<usize>,
    ) -> WrapLayout {
        Self::build_inner(doc, wrap_cols, fold_ranges, folded, None)
    }

    /// Build a layout that reserves display cells for inline decorations.
    /// `inlay_widths` maps a logical line to `(col, width)` entries sorted by
    /// column; a hint at a column occupies cells before the character at that
    /// column and wraps with the row that contains it.
    pub fn build_with_inlay_widths(
        doc: &TextDocument,
        wrap_cols: usize,
        fold_ranges: &[(usize, usize)],
        folded: &HashSet<usize>,
        inlay_widths: &HashMap<usize, Vec<(usize, usize)>>,
    ) -> WrapLayout {
        Self::build_inner(doc, wrap_cols, fold_ranges, folded, Some(inlay_widths))
    }

    fn build_inner(
        doc: &TextDocument,
        wrap_cols: usize,
        fold_ranges: &[(usize, usize)],
        folded: &HashSet<usize>,
        inlay_widths: Option<&HashMap<usize, Vec<(usize, usize)>>>,
    ) -> WrapLayout {
        let wrap_cols = wrap_cols.max(1);
        let line_count = doc.line_count();
        let mut fold_ends: HashMap<usize, usize> = HashMap::new();
        for &(start, end) in fold_ranges {
            if end > start {
                fold_ends
                    .entry(start)
                    .and_modify(|e| *e = (*e).max(end))
                    .or_insert(end);
            }
        }
        let mut rows: Vec<WrapRow> = Vec::with_capacity(line_count);
        let mut line_first_row: Vec<usize> = Vec::with_capacity(line_count + 1);
        let mut hidden_until = 0usize;
        for i in 0..line_count {
            line_first_row.push(rows.len());
            if i < hidden_until {
                continue;
            }
            let foldable = fold_ends.contains_key(&i);
            let is_folded = foldable && folded.contains(&i);
            if wrap_cols == usize::MAX {
                // Fold-only layout: one row per visible line, no char scan.
                let len = doc.line_len(i);
                rows.push(WrapRow {
                    line: i,
                    start_col: 0,
                    end_col: len,
                    first: true,
                    foldable,
                    folded: is_folded,
                });
                if is_folded {
                    if let Some(end) = fold_ends.get(&i) {
                        hidden_until = hidden_until.max(*end + 1);
                    }
                }
                continue;
            }
            let line = doc.line(i);
            if line.is_empty() {
                rows.push(WrapRow {
                    line: i,
                    start_col: 0,
                    end_col: 0,
                    first: true,
                    foldable,
                    folded: is_folded,
                });
            } else {
                let line_hints: &[(usize, usize)] = inlay_widths
                    .and_then(|widths| widths.get(&i))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let mut hint_ptr = 0usize;
                let mut start = 0usize;
                let mut disp = 0usize;
                let mut first = true;
                let mut col = 0usize;
                // Iterate the line in place instead of collecting a `Vec<char>`
                // per line on every wrap-layout rebuild.
                for ch in line.chars() {
                    let idx = col;
                    col += 1;
                    let mut hint_w = 0usize;
                    while hint_ptr < line_hints.len() && line_hints[hint_ptr].0 < idx {
                        hint_ptr += 1;
                    }
                    while hint_ptr < line_hints.len() && line_hints[hint_ptr].0 == idx {
                        hint_w = hint_w.saturating_add(line_hints[hint_ptr].1);
                        hint_ptr += 1;
                    }
                    let preview_w = if ch == '\t' {
                        TAB_WIDTH - ((disp + hint_w) % TAB_WIDTH)
                    } else {
                        1
                    };
                    if disp > 0
                        && disp.saturating_add(hint_w).saturating_add(preview_w) > wrap_cols
                        && idx > start
                    {
                        rows.push(WrapRow {
                            line: i,
                            start_col: start,
                            end_col: idx,
                            first,
                            foldable,
                            folded: is_folded,
                        });
                        first = false;
                        start = idx;
                        disp = 0;
                    }
                    disp = disp.saturating_add(hint_w);
                    let w = if ch == '\t' {
                        TAB_WIDTH - (disp % TAB_WIDTH)
                    } else {
                        1
                    };
                    disp = disp.saturating_add(w);
                }
                if start < col || rows.len() == line_first_row[i] {
                    rows.push(WrapRow {
                        line: i,
                        start_col: start,
                        end_col: col,
                        first,
                        foldable,
                        folded: is_folded,
                    });
                }
            }
            if is_folded {
                if let Some(end) = fold_ends.get(&i) {
                    hidden_until = hidden_until.max(*end + 1);
                }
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

/// Return the byte offset just past a single-quoted char literal starting at
/// `start`, or `None` when the quote is a lifetime/digit-separator apostrophe.
fn char_literal_end(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    let mut j = start + 1;
    if j >= len {
        return None;
    }
    if bytes[j] == b'\\' {
        j += 1;
        if j >= len {
            return None;
        }
        match bytes[j] {
            b'u' if j + 1 < len && bytes[j + 1] == b'{' => {
                j += 2;
                while j < len && bytes[j] != b'}' {
                    j += 1;
                }
                if j >= len {
                    return None;
                }
                j += 1;
            }
            b'x' => {
                j += 1;
                let mut digits = 0;
                while j < len && digits < 2 && bytes[j].is_ascii_hexdigit() {
                    j += 1;
                    digits += 1;
                }
                if digits < 2 {
                    return None;
                }
            }
            b'0'..=b'7' => {
                let mut digits = 0;
                while j < len && digits < 3 && (b'0'..=b'7').contains(&bytes[j]) {
                    j += 1;
                    digits += 1;
                }
            }
            _ => j += 1,
        }
    } else if bytes[j] < 0x80 {
        j += 1;
    } else {
        let width = if bytes[j] & 0xE0 == 0xC0 {
            2
        } else if bytes[j] & 0xF0 == 0xE0 {
            3
        } else if bytes[j] & 0xF8 == 0xF0 {
            4
        } else {
            1
        };
        j = (j + width).min(len);
    }
    (j < len && bytes[j] == b'\'').then_some(j + 1)
}

/// Heuristic fold ranges `(start_line, end_line)` (lines `start+1..=end` are
/// hidden when folded). Braces for C-like languages, indentation for
/// Python/YAML. Empty for files above `MAX_WRAP_LINES`.
///
/// Runs directly over line bytes and keeps only a small stack, so detecting
/// folds after an edit does not allocate per-line char buffers or rescan
/// nested blocks quadratically.
pub fn detect_folds(doc: &TextDocument) -> Vec<(usize, usize)> {
    detect_folds_with_strategy(doc, crate::model::settings::FoldingStrategy::Auto)
}

/// Detect heuristic fold ranges using `strategy`. `Auto` keeps the language's
/// native heuristic (braces or indentation); `Indentation` forces the
/// indentation stack even for brace-based languages.
pub fn detect_folds_with_strategy(
    doc: &TextDocument,
    strategy: crate::model::settings::FoldingStrategy,
) -> Vec<(usize, usize)> {
    use crate::model::settings::FoldingStrategy;

    let line_count = doc.line_count();
    if line_count > MAX_WRAP_LINES {
        return Vec::new();
    }
    let lang = doc.language;
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let use_indent = match strategy {
        FoldingStrategy::Indentation => true,
        FoldingStrategy::Auto => lang.indent_folds(),
    };
    if use_indent {
        indent_fold_ranges(doc, line_count, &mut ranges);
    } else if strategy == FoldingStrategy::Auto && lang.brace_folds() {
        brace_fold_ranges(doc, line_count, &mut ranges);
    }
    ranges.extend(region_fold_ranges(doc));
    ranges.extend(block_comment_fold_ranges(doc));
    ranges.extend(import_fold_ranges(doc));
    // Sort by start ascending, keep the longest range per start.
    ranges.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut out: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = out.last_mut() {
            if last.0 == start {
                last.1 = last.1.max(end);
                continue;
            }
        }
        out.push((start, end));
    }
    out
}

fn indent_fold_ranges(
    doc: &TextDocument,
    line_count: usize,
    ranges: &mut Vec<(usize, usize)>,
) {
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut last_meaningful: Option<usize> = None;
    for i in 0..line_count {
        let line = doc.line(i);
        let bytes = line.as_bytes();
        let mut p = 0;
        while p < bytes.len() && (bytes[p] == b' ' || bytes[p] == b'\t') {
            p += 1;
        }
        if p >= bytes.len() || bytes[p] == b'#' {
            continue;
        }
        let mut indent = 0usize;
        for &b in &bytes[..p] {
            if b == b'\t' {
                indent += TAB_WIDTH - (indent % TAB_WIDTH);
            } else {
                indent += 1;
            }
        }
        while let Some(&(top_indent, start)) = stack.last() {
            if indent > top_indent {
                break;
            }
            stack.pop();
            if let Some(end) = last_meaningful {
                if end > start {
                    ranges.push((start, end));
                }
            }
        }
        stack.push((indent, i));
        last_meaningful = Some(i);
    }
    while let Some((_, start)) = stack.pop() {
        if let Some(end) = last_meaningful {
            if end > start {
                ranges.push((start, end));
            }
        }
    }
}

fn brace_fold_ranges(
    doc: &TextDocument,
    line_count: usize,
    ranges: &mut Vec<(usize, usize)>,
) {
    let mut stack: Vec<usize> = Vec::new();
    let mut in_block_comment = false;
    // Template literals may span lines; single/double quotes are reset at each
    // line end below so Rust lifetimes ('a) don't look like unclosed strings.
    let mut in_string: Option<u8> = None;
    for i in 0..line_count {
        let line = doc.line(i);
        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut k = 0usize;
        while k < len {
            let ch = bytes[k];
            if in_block_comment {
                if ch == b'*' && k + 1 < len && bytes[k + 1] == b'/' {
                    in_block_comment = false;
                    k += 2;
                } else {
                    k += 1;
                }
                continue;
            }
            if let Some(q) = in_string {
                if ch == b'\\' {
                    k += 2;
                } else {
                    if ch == q {
                        in_string = None;
                    }
                    k += 1;
                }
                continue;
            }
            if ch == b'/' && k + 1 < len {
                let next = bytes[k + 1];
                if next == b'/' {
                    break;
                }
                if next == b'*' {
                    in_block_comment = true;
                    k += 2;
                    continue;
                }
            }
            if ch == b'\'' {
                // Rust lifetimes (`'a`) and C++ digit separators (`1'000`) are
                // not strings; only skip real char literals so braces after
                // them still count.
                if let Some(end) = char_literal_end(bytes, k) {
                    k = end;
                } else {
                    k += 1;
                }
                continue;
            }
            if ch == b'"' || ch == b'`' {
                in_string = Some(ch);
                k += 1;
                continue;
            }
            if ch == b'{' {
                stack.push(i);
            } else if ch == b'}' {
                if let Some(start) = stack.pop() {
                    if i > start {
                        ranges.push((start, i));
                    }
                }
            }
            k += 1;
        }
        if in_string != Some(b'`') {
            in_string = None;
        }
    }
}

/// Parse a VS Code region marker from a (trimmed) comment line.
/// `Some(true)` is `region`, `Some(false)` is `endregion`.
fn region_marker_word(rest: &str) -> Option<bool> {
    let rest = rest.trim_start().trim_start_matches('#').trim_start();
    let word: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    if word.eq_ignore_ascii_case("region") {
        Some(true)
    } else if word.eq_ignore_ascii_case("endregion") {
        Some(false)
    } else {
        None
    }
}

/// Match a region folding marker for `lang`. Supports the common VS Code
/// forms: `#region` / `#endregion` (Python, shell, C#), `// region`
/// (C-like), `-- region` (SQL/Lua) and `#pragma region` (C/C++).
fn region_marker(line: &str, lang: crate::model::syntax::Language) -> Option<bool> {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("#pragma") {
        if rest.starts_with(|c: char| c.is_whitespace()) {
            return region_marker_word(rest);
        }
    }
    if matches!(lang, crate::model::syntax::Language::CSharp) {
        if let Some(rest) = trimmed.strip_prefix('#') {
            if let Some(marker) = region_marker_word(rest) {
                return Some(marker);
            }
        }
    }
    let prefix = lang.line_comment()?.trim_end();
    let rest = trimmed.strip_prefix(prefix)?;
    region_marker_word(rest)
}

/// Fold ranges for region folding markers (`#region` / `// region` / ...).
pub fn region_fold_ranges(doc: &TextDocument) -> Vec<(usize, usize)> {
    let lang = doc.language;
    if lang.line_comment().is_none() && !matches!(lang, crate::model::syntax::Language::CSharp) {
        return Vec::new();
    }
    let mut stack: Vec<usize> = Vec::new();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for i in 0..doc.line_count() {
        let Some(start) = region_marker(&doc.line(i), lang) else {
            continue;
        };
        if start {
            stack.push(i);
        } else if let Some(open) = stack.pop() {
            if i > open {
                ranges.push((open, i));
            }
        }
    }
    ranges
}

/// Multi-line block comment ranges according to the language's configured
/// block comment delimiters (for example `/* ... */` or Python docstrings).
pub fn block_comment_fold_ranges(doc: &TextDocument) -> Vec<(usize, usize)> {
    let Some((open, close)) = doc.language.block_comment() else {
        return Vec::new();
    };
    if open.is_empty() || close.is_empty() {
        return Vec::new();
    }
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut in_comment_from: Option<usize> = None;
    for i in 0..doc.line_count() {
        let line = doc.line(i);
        let mut idx = 0usize;
        if let Some(start_line) = in_comment_from {
            if let Some(close_pos) = line[idx..].find(&close) {
                if i > start_line {
                    ranges.push((start_line, i));
                }
                in_comment_from = None;
                idx += close_pos + close.len();
            } else {
                continue;
            }
        }
        while idx < line.len() {
            let Some(open_rel) = line[idx..].find(&open) else {
                break;
            };
            let open_pos = idx + open_rel;
            let after_open = open_pos + open.len();
            if let Some(close_rel) = line[after_open..].find(&close) {
                let close_pos = after_open + close_rel;
                idx = close_pos + close.len();
                if idx >= line.len() {
                    break;
                }
            } else {
                in_comment_from = Some(i);
                break;
            }
        }
    }
    ranges
}

fn is_import_comment_line(line: &str, lang: crate::model::syntax::Language) -> bool {
    if let Some(prefix) = lang.line_comment() {
        let prefix = prefix.trim();
        if !prefix.is_empty() && line.starts_with(prefix) {
            return true;
        }
    }
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') || trimmed.starts_with("*/") {
        return true;
    }
    matches!(lang, crate::model::syntax::Language::Python) && trimmed.starts_with('#')
}

fn line_starts_import(line: &str, lang: crate::model::syntax::Language) -> bool {
    use crate::model::syntax::Language;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    match lang {
        Language::Rust => {
            trimmed.starts_with("use ")
                || trimmed.starts_with("pub use ")
                || trimmed.starts_with("extern crate ")
        }
        Language::JavaScript | Language::TypeScript => {
            trimmed.starts_with("import ")
                || trimmed.starts_with("import{")
                || trimmed.starts_with("import\"")
                || trimmed.starts_with("import'")
                || trimmed.starts_with("import*")
                || (trimmed.starts_with("export ") && trimmed.contains(" from "))
        }
        Language::Python => {
            trimmed.starts_with("import ")
                || (trimmed.starts_with("from ") && trimmed.contains(" import"))
        }
        Language::Go => {
            trimmed == "import"
                || trimmed.starts_with("import (")
                || trimmed.starts_with("import \"")
                || trimmed.starts_with("import `")
        }
        Language::Java
        | Language::CSharp
        | Language::Swift
        | Language::Php => {
            trimmed.starts_with("import ") || trimmed.starts_with("using ")
        }
        _ => false,
    }
}

fn import_depth_delta(line: &str) -> isize {
    let mut depth = 0isize;
    for ch in line.chars() {
        match ch {
            '{' | '(' => depth += 1,
            '}' | ')' => depth -= 1,
            _ => {}
        }
    }
    depth
}

/// Leading import block fold range for languages with import statements.
pub fn import_fold_ranges(doc: &TextDocument) -> Vec<(usize, usize)> {
    use crate::model::syntax::Language;
    let lang = doc.language;
    if !matches!(
        lang,
        Language::Rust
            | Language::JavaScript
            | Language::TypeScript
            | Language::Python
            | Language::Go
            | Language::Java
            | Language::CSharp
            | Language::Swift
            | Language::Php
    ) {
        return Vec::new();
    }
    let mut first: Option<usize> = None;
    let mut last: Option<usize> = None;
    let mut depth = 0isize;
    let mut started = false;
    for i in 0..doc.line_count() {
        let line = doc.line(i);
        let trimmed = line.trim();
        if started && depth > 0 {
            last = Some(i);
            depth = (depth + import_depth_delta(&line)).max(0);
            continue;
        }
        if trimmed.is_empty() || is_import_comment_line(&line, lang) {
            if !started || depth == 0 {
                // Allow leading comments/blank lines and comments between
                // consecutive import statements.
                continue;
            }
            continue;
        }
        if line_starts_import(&line, lang) {
            if first.is_none() {
                first = Some(i);
            }
            started = true;
            last = Some(i);
            depth = (depth + import_depth_delta(&line)).max(0);
        } else {
            break;
        }
    }
    match (first, last) {
        (Some(start), Some(end)) if end > start => vec![(start, end)],
        _ => Vec::new(),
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
        let w = WrapLayout::build(&d, 4, &[], &HashSet::new());
        // line 0: "abcd" "efgh" "ij"; line 1: ""; line 2: "shor" "t"; line 3: ""
        assert_eq!(w.row_count(), 3 + 1 + 2 + 1);
        let rows: Vec<_> = w.rows().to_vec();
        assert_eq!(rows[0], WrapRow { line: 0, start_col: 0, end_col: 4, first: true, foldable: false, folded: false });
        assert_eq!(rows[1], WrapRow { line: 0, start_col: 4, end_col: 8, first: false, foldable: false, folded: false });
        assert_eq!(rows[2], WrapRow { line: 0, start_col: 8, end_col: 10, first: false, foldable: false, folded: false });
        assert_eq!(rows[3], WrapRow { line: 1, start_col: 0, end_col: 0, first: true, foldable: false, folded: false });
        assert_eq!(rows[4], WrapRow { line: 2, start_col: 0, end_col: 4, first: true, foldable: false, folded: false });
        assert_eq!(rows[5], WrapRow { line: 2, start_col: 4, end_col: 5, first: false, foldable: false, folded: false });
        assert_eq!(rows[6].line, 3);
        assert_eq!(w.rows_for_line(2), 4..6);
        assert_eq!(w.row_for_line_start(3), 6);
    }

    #[test]
    fn inlay_hint_width_shifts_wrap_boundaries() {
        let d = doc("abcdef\nxyz\n");
        // Hint at col 2 with width 2 fills cols 2..4, so "c" moves to the
        // next row: row 0 = cols 0..3, row 1 = cols 3..6.
        let mut widths = HashMap::new();
        widths.insert(0, vec![(2, 2)]);
        let w = WrapLayout::build_with_inlay_widths(&d, 5, &[], &HashSet::new(), &widths);
        let rows: Vec<_> = w.rows().to_vec();
        assert_eq!(rows[0], WrapRow { line: 0, start_col: 0, end_col: 3, first: true, foldable: false, folded: false });
        assert_eq!(rows[1], WrapRow { line: 0, start_col: 3, end_col: 6, first: false, foldable: false, folded: false });
        assert_eq!(rows[2].line, 1);
        assert_eq!(rows[2].start_col, 0);
        assert_eq!(rows[2].end_col, 3);

        // A hint at a wrap boundary belongs to the following row, so it does
        // not add width to the row that ends at its column.
        let mut boundary = HashMap::new();
        boundary.insert(0, vec![(3, 2)]);
        let w = WrapLayout::build_with_inlay_widths(&d, 4, &[], &HashSet::new(), &boundary);
        let rows: Vec<_> = w.rows().to_vec();
        assert_eq!(rows[0], WrapRow { line: 0, start_col: 0, end_col: 3, first: true, foldable: false, folded: false });
        assert_eq!(rows[1], WrapRow { line: 0, start_col: 3, end_col: 5, first: false, foldable: false, folded: false });
        assert_eq!(rows[2], WrapRow { line: 0, start_col: 5, end_col: 6, first: false, foldable: false, folded: false });
        assert_eq!(rows[3].line, 1);
    }

    #[test]
    fn tabs_and_unicode_wrap_by_display_columns() {
        // Tab at col 0 is 4 columns wide; wrap_cols=4 puts it alone on row 0.
        let d = doc("\tX\néééééé");
        let w = WrapLayout::build(&d, 4, &[], &HashSet::new());
        let rows: Vec<_> = w.rows().to_vec();
        assert_eq!(rows[0], WrapRow { line: 0, start_col: 0, end_col: 1, first: true, foldable: false, folded: false });
        assert_eq!(rows[1], WrapRow { line: 0, start_col: 1, end_col: 2, first: false, foldable: false, folded: false });
        // 6 unicode chars -> 4 + 2.
        assert_eq!(rows[2], WrapRow { line: 1, start_col: 0, end_col: 4, first: true, foldable: false, folded: false });
        assert_eq!(rows[3], WrapRow { line: 1, start_col: 4, end_col: 6, first: false, foldable: false, folded: false });
    }

    #[test]
    fn position_row_round_trips_and_boundaries() {
        let d = doc("abcdefghij");
        let w = WrapLayout::build(&d, 4, &[], &HashSet::new());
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
        let w = WrapLayout::build(&d, 10, &[], &HashSet::new());
        assert_eq!(w.position_at(&d, 0, 400), Some(Position::new(0, 3)));
        assert_eq!(w.row_of_position(0, 99), Some((0, 99)));
        assert!(w.row(5).is_none());
        assert!(w.position_at(&d, 5, 0).is_none());
    }

    #[test]
    fn tab_continuation_display_offsets() {
        let d = doc("a\tbcdef");
        // widths: 'a'=1, tab to 4, then bcdef. wrap_cols 5 -> row0: a+tab+b (a=1,tab=3->4,b=5);
        let w = WrapLayout::build(&d, 5, &[], &HashSet::new());
        let rows: Vec<_> = w.rows().to_vec();
        assert_eq!(rows[0], WrapRow { line: 0, start_col: 0, end_col: 3, first: true, foldable: false, folded: false });
        assert_eq!(rows[1], WrapRow { line: 0, start_col: 3, end_col: 7, first: false, foldable: false, folded: false });
        // Cursor at col 1 (the tab) is display col 1 in row 0; col 2 (b) = 4.
        assert_eq!(w.line_display_col(&d, 0, 1), 1);
        assert_eq!(w.line_display_col(&d, 0, 2), 4);
        // Row 1 local offsets are relative to col 3.
        assert_eq!(w.line_display_col(&d, 1, 5), 2);
    }

    #[test]
    fn folds_hide_lines_and_mark_rows() {
        let d = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.rs")),
            "fn a() {\n    x |\n    y |\n}\nfn b() {}\n",
        );
        let ranges = detect_folds(&d);
        assert!(ranges.contains(&(0, 3)), "{ranges:?}");
        let mut folded = HashSet::new();
        folded.insert(0usize);
        let w = WrapLayout::build(&d, usize::MAX, &ranges, &folded);
        // Visible lines: 0, 4, 5. Hidden 1..=3 have no rows.
        assert_eq!(w.row_count(), 3);
        assert_eq!(w.row(0).unwrap().line, 0);
        assert_eq!(w.row(1).unwrap().line, 4);
        assert_eq!(w.row(2).unwrap().line, 5);
        assert!(w.row(0).unwrap().foldable && w.row(0).unwrap().folded);
        assert!(w.rows_for_line(2).is_empty());
        assert_eq!(w.row_of_position(2, 0), None);
        assert_eq!(w.row_of_position(4, 0).map(|(r, _)| r), Some(1));
    }

    #[test]
    fn braces_inside_multiline_template_literals_do_not_create_folds() {
        let js = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.js")),
            "function f() {\n  const s = `\n    } {\n  `;\n  if (x) {\n    y();\n  }\n}\n",
        );
        let ranges = detect_folds(&js);
        assert!(ranges.contains(&(0, 7)), "{ranges:?}");
        assert!(ranges.contains(&(4, 6)), "{ranges:?}");
        assert!(!ranges.iter().any(|&(s, e)| s == 0 && e != 7), "{ranges:?}");
    }

    #[test]
    fn apostrophes_in_lifetimes_and_digit_separators_do_not_hide_braces() {
        let rs = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.rs")),
            "fn f<'static>() {\n    let c = '{';\n    let d = '\\'';\n}\n",
        );
        let ranges = detect_folds(&rs);
        assert!(ranges.contains(&(0, 3)), "{ranges:?}");

        let cpp = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.cpp")),
            "void f() {\n    int n = 1'000'000;\n    char q = '\\'';\n}\n",
        );
        let ranges = detect_folds(&cpp);
        assert!(ranges.contains(&(0, 3)), "{ranges:?}");
    }

    #[test]
    fn detects_brace_and_indentation_folds() {
        let rs = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.rs")),
            "fn a() {\n    if x {\n        y();\n    }\n}\nfn b() {}\n",
        );
        let ranges = detect_folds(&rs);
        assert!(ranges.contains(&(0, 4)), "{ranges:?}");
        assert!(ranges.contains(&(1, 3)), "{ranges:?}");
        // Single-line braces do not produce a fold range.
        assert!(!ranges.iter().any(|(s, e)| s == e));

        let py = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.py")),
            "def f():\n    a = 1\n    b = 2\n\nc = 3\n",
        );
        let ranges = detect_folds(&py);
        assert!(ranges.contains(&(0, 2)), "{ranges:?}");
        assert!(!ranges.iter().any(|(s, _)| *s == 4));
    }

    #[test]
    fn detects_comment_region_folds() {
        let py = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.py")),
            "#region helpers\nx = 1\ny = 2\n#endregion\n# not region\n",
        );
        let ranges = detect_folds(&py);
        assert_eq!(ranges, vec![(0, 3)], "{ranges:?}");

        let rs = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.rs")),
            "// #region setup\nfn a() {}\n// #endregion\n// region spaced\nlet x = 1;\n// endregion\n",
        );
        let ranges = detect_folds(&rs);
        assert!(ranges.contains(&(0, 2)), "{ranges:?}");
        assert!(ranges.contains(&(3, 5)), "{ranges:?}");

        let cpp = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.cpp")),
            "#pragma region p\nint x;\n#pragma endregion\n",
        );
        let ranges = detect_folds(&cpp);
        assert!(ranges.contains(&(0, 2)), "{ranges:?}");

        let cs = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.cs")),
            "#region c\nclass C {}\n#endregion\n",
        );
        let ranges = detect_folds(&cs);
        assert!(ranges.contains(&(0, 2)), "{ranges:?}");

        // Unmatched end and malformed markers do not produce ranges.
        let py = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.py")),
            "#endregion\n# regions\nx = 1\n",
        );
        assert!(detect_folds(&py).is_empty());
    }

    #[test]
    fn detects_block_comment_and_import_fold_ranges() {
        let rs = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.rs")),
            "/* block\n   comment\n*/\nfn a() {}\n",
        );
        assert_eq!(block_comment_fold_ranges(&rs), vec![(0, 2)]);
        assert!(detect_folds(&rs).contains(&(0, 2)));

        let py = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.py")),
            "def f():\n    \"\"\"doc\n    text\n    \"\"\"\n    return 1\n",
        );
        assert_eq!(block_comment_fold_ranges(&py), vec![(1, 3)]);

        let single = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.rs")),
            "/* one line */\n",
        );
        assert!(block_comment_fold_ranges(&single).is_empty());

        let ts = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.ts")),
            "import a from 'a';\nimport {\n  b,\n  c\n} from 'b';\n\nconst x = 1;\n",
        );
        assert_eq!(import_fold_ranges(&ts), vec![(0, 4)]);
        assert!(detect_folds(&ts).contains(&(0, 4)));

        let py_imports = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.py")),
            "import os\nfrom x import (\n    a,\n    b,\n)\n\nx = 1\n",
        );
        assert_eq!(import_fold_ranges(&py_imports), vec![(0, 4)]);

        let rust_imports = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.rs")),
            "use std::fmt;\nuse std::fs::{\n    File,\n};\nfn main() {}\n",
        );
        assert_eq!(import_fold_ranges(&rust_imports), vec![(0, 3)]);
    }

    #[test]
    fn folding_strategy_switches_brace_language_to_indentation() {
        use crate::model::settings::FoldingStrategy;

        let rs = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.rs")),
            "fn f() {\n    if true {\n        let x = 1;\n    }\n}\n",
        );
        let auto = detect_folds(&rs);
        assert!(auto.contains(&(0, 4)), "{auto:?}");
        let indent = detect_folds_with_strategy(&rs, FoldingStrategy::Indentation);
        assert!(!indent.contains(&(0, 4)), "{indent:?}");
        assert!(indent.contains(&(0, 3)), "{indent:?}");

        let py = TextDocument::from_text(
            Some(std::path::PathBuf::from("a.py")),
            "def f():\n    if True:\n        x = 1\n    return x\n",
        );
        assert_eq!(
            detect_folds_with_strategy(&py, FoldingStrategy::Indentation),
            detect_folds_with_strategy(&py, FoldingStrategy::Auto)
        );
    }
}
