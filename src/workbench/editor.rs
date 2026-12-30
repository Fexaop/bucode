//! The editor area: tabs, breadcrumbs, the virtualized text view, cursor,
//! selection, find widget, and keyboard/mouse handling for editing.

use std::borrow::Cow;
use std::collections::HashMap;

use blenderui::css::{Decl, Prop, Tok};
use blenderui::prelude::*;

use std::rc::Rc;

use crate::model::document::{
    FindMatch, LineCommentMode, Motion, Position, Selection, TAB_WIDTH, TextDocument,
    byte_of_col, char_col_from_utf16, display_col, expand_tabs_with_width,
};
use crate::model::keymap::{Chord, Lookup, normalize_key};
use crate::model::settings::{
    CursorSmoothCaretAnimation, MinimapShowSlider, MinimapSize, RenderWhitespace, Theme,
};
use crate::model::syntax::{Language, Token, TokenKind};
use crate::model::theme::ColorTheme;

use super::LINE_H;
use super::extensions::expand_snippet;
use super::icons;
use super::{
    CodeLensSpan, EditorLayout, EditorSplit, FindCache, FocusArea, InlayHintSpan, OpenDoc,
    Overlay, SEMANTIC_MODIFIER_CLASSES, ScopeSymbolCache, SemanticTokenSpan, SidebarView,
    SplitOrientation, TEXT_PAD, Workbench,
};

/// Per-group element ids must stay unique across split editor panes; the
/// primary group keeps the bare id so single-pane lookups stay allocation-free.
fn group_scoped_id(base: &'static str, group: usize) -> Cow<'static, str> {
    if group == 0 {
        Cow::Borrowed(base)
    } else {
        Cow::Owned(format!("{base}-{group}"))
    }
}

/// One visible display row (a logical line, or a wrapped segment of it).
struct RowView {
    row: usize,
    line: usize,
    start_col: usize,
    end_col: usize,
    first_seg: bool,
    foldable: bool,
    folded: bool,
    line_len: usize,
    text: Rc<String>,
}

/// Maximum display columns scanned for leading indentation per visible row.
/// Long whitespace-only runs beyond this cannot produce visible guides after
/// the viewport width cap and must not make rendering O(line length).
const MAX_INDENT_SCAN_DISP: usize = 4096;
/// Hard cap on guide lines emitted for one row (covers very narrow glyphs).
const MAX_GUIDES_PER_ROW: usize = 256;

/// Display width of a line's leading spaces/tabs, bounded to `limit_disp`
/// display columns (stops once it reaches the limit; callers only draw
/// guides inside the visible viewport range).
fn leading_indent_display(text: &str, limit_disp: usize) -> usize {
    let limit_disp = limit_disp.max(TAB_WIDTH);
    let mut disp = 0usize;
    for ch in text.chars() {
        match ch {
            ' ' => disp += 1,
            '\t' => disp += TAB_WIDTH - (disp % TAB_WIDTH),
            _ => break,
        }
        if disp >= limit_disp {
            break;
        }
    }
    disp
}

/// Guide column highlighted for the active line: the deepest indentation
/// stop strictly inside the line's leading indentation.
fn active_indent_guide_col(indent_disp: usize) -> Option<usize> {
    (indent_disp > 0).then(|| ((indent_disp - 1) / TAB_WIDTH) * TAB_WIDTH)
}

/// Indent guide colors derived from the active color theme.
fn indent_guide_colors(theme: &ColorTheme) -> (Rgba, Rgba) {
    let (guide, active) = match theme.kind {
        Theme::Light => (rgb(0x000000).opacity(0.09), rgb(0x000000).opacity(0.36)),
        Theme::HighContrast => (rgb(0xd4d4d4).opacity(0.3), rgb(0xffffff).opacity(0.8)),
        _ => (rgb(0xffffff).opacity(0.09), rgb(0xffffff).opacity(0.36)),
    };
    let color = |var: &str, fallback: Rgba| -> Rgba {
        theme
            .vars
            .get(var)
            .and_then(|s| parse_color(s))
            .unwrap_or(fallback)
    };
    (
        color("indent-guide", guide),
        color("indent-guide-active", active),
    )
}

/// Ruler line color derived from the active color theme.
fn ruler_color(theme: &ColorTheme) -> Rgba {
    let fallback = match theme.kind {
        Theme::Light => rgb(0x000000).opacity(0.12),
        Theme::HighContrast => rgb(0xd4d4d4).opacity(0.4),
        _ => rgb(0xffffff).opacity(0.12),
    };
    theme
        .vars
        .get("ruler")
        .and_then(|s| parse_color(s))
        .unwrap_or(fallback)
}

/// Marker glyph used for a rendered space and tab.
const WS_DOT: char = '·';
const WS_TAB: char = '→';

/// Whether a whitespace character at `byte` (into the full line `text`)
/// should be drawn with a visible marker under `mode`.
fn whitespace_marker_visible(
    ch: char,
    text: &str,
    byte: usize,
    mode: RenderWhitespace,
    trailing_start: usize,
    selection: &[(usize, usize)],
) -> bool {
    if ch != ' ' && ch != '\t' {
        return false;
    }
    match mode {
        RenderWhitespace::None => false,
        RenderWhitespace::All => true,
        RenderWhitespace::Trailing => byte >= trailing_start,
        RenderWhitespace::Selection => selection
            .iter()
            .any(|&(start, end)| byte >= start && byte < end),
        RenderWhitespace::Boundary => {
            if ch == '\t' {
                return true;
            }
            // Boundary hides only a single space between non-whitespace
            // characters; runs of spaces, tabs, and edge whitespace render.
            let bytes = text.as_bytes();
            let prev_ws = byte > 0 && matches!(bytes[byte - 1], b' ' | b'\t');
            let next_ws = bytes
                .get(byte + 1)
                .is_some_and(|b| matches!(*b, b' ' | b'\t'));
            prev_ws || next_ws || byte == 0 || byte + 1 >= bytes.len()
        }
    }
}

/// Per-row whitespace rendering parameters (precomputed once per visible row
/// so the span generator does no line-level scanning per token run).
struct WsRow {
    mode: RenderWhitespace,
    /// First byte of trailing whitespace within this row segment, or
    /// `usize::MAX` when the row has no rendered trailing whitespace.
    trailing_start: usize,
    /// Selection byte ranges for `selection` mode (clipped to this row).
    selection: Vec<(usize, usize)>,
}

impl WsRow {
    fn for_row(
        rv: &RowView,
        sel_range: Option<(Position, Position)>,
        extra: &[(Position, Position)],
        mode: RenderWhitespace,
    ) -> Self {
        let mut row = Self {
            mode,
            trailing_start: usize::MAX,
            selection: Vec::new(),
        };
        match mode {
            RenderWhitespace::None
            | RenderWhitespace::All
            | RenderWhitespace::Boundary => {}
            RenderWhitespace::Trailing => {
                // Trailing whitespace only exists at the end of the logical
                // line, so wrapped segments that stop earlier contribute none.
                // Scanning backward is bounded to this visible row segment.
                if rv.end_col == rv.line_len {
                    let bytes = rv.text.as_bytes();
                    let start_byte = byte_of_col(&rv.text, rv.start_col);
                    let mut i = rv.text.len();
                    while i > start_byte && matches!(bytes[i - 1], b' ' | b'\t') {
                        i -= 1;
                    }
                    row.trailing_start = i;
                }
            }
            RenderWhitespace::Selection => {
                for (s, e) in sel_range.into_iter().chain(extra.iter().copied()) {
                    if rv.line < s.line || rv.line > e.line {
                        continue;
                    }
                    let sc_raw = if rv.line == s.line { s.col } else { 0 };
                    let ec_raw = if rv.line == e.line { e.col } else { rv.line_len };
                    let sc = sc_raw.max(rv.start_col);
                    let ec = ec_raw.min(rv.end_col);
                    if ec > sc {
                        let start_byte = byte_of_col(&rv.text, sc);
                        let end_byte = byte_of_col(&rv.text, ec);
                        if end_byte > start_byte {
                            row.selection.push((start_byte, end_byte));
                        }
                    }
                }
            }
        }
        row
    }

    fn active(&self) -> bool {
        self.mode != RenderWhitespace::None
    }

    fn marks(&self, text: &str, byte: usize, ch: char) -> bool {
        whitespace_marker_visible(
            ch,
            text,
            byte,
            self.mode,
            self.trailing_start,
            &self.selection,
        )
    }
}

/// Expand tabs and push styled spans for `text[s..e]`, optionally replacing
/// spaces/tabs with visible whitespace markers (`·`/`→`). When whitespace
/// rendering is off this is exactly `expand_tabs_with_width` plus one span.
fn push_expanded_chunk(
    spans: &mut Vec<AnyElement>,
    text: &str,
    s: usize,
    e: usize,
    disp: &mut usize,
    style: SpanStyle,
    id: Option<String>,
    ws: &WsRow,
    brackets: &[(usize, usize)],
) {
    if e <= s {
        return;
    }
    if !ws.active() && brackets.is_empty() {
        let (expanded, next) = expand_tabs_with_width(&text[s..e], *disp);
        *disp = next;
        spans.push(styled_span(style, expanded, id));
        return;
    }
    let mut id = id;
    let mut normal = String::new();
    let mut marker = String::new();
    let mut cur_disp = *disp;
    let mut byte = s;
    for ch in text[s..e].chars() {
        let this_byte = byte;
        byte += ch.len_utf8();
        if ch == '\t' {
            let width = TAB_WIDTH - (cur_disp % TAB_WIDTH);
            if ws.marks(text, this_byte, ch) {
                if !normal.is_empty() {
                    let content = std::mem::take(&mut normal);
                    spans.push(styled_span(style, content, id.take()));
                }
                marker.push(WS_TAB);
                for _ in 1..width {
                    marker.push(' ');
                }
            } else {
                for _ in 0..width {
                    normal.push(' ');
                }
            }
            cur_disp += width;
        } else if ch == ' ' && ws.marks(text, this_byte, ch) {
            if !normal.is_empty() {
                let content = std::mem::take(&mut normal);
                spans.push(styled_span(style, content, id.take()));
            }
            marker.push(WS_DOT);
            cur_disp += 1;
        } else {
            if !marker.is_empty() {
                let content = std::mem::take(&mut marker);
                spans.push(styled_span(SpanStyle::class("ws"), content, None));
            }
            let bracket_color = if brackets.is_empty() {
                None
            } else {
                brackets
                    .binary_search_by_key(&this_byte, |&(b, _)| b)
                    .ok()
                    .map(|i| brackets[i].1)
            };
            if let Some(color) = bracket_color {
                if !normal.is_empty() {
                    let content = std::mem::take(&mut normal);
                    spans.push(styled_span(style, content, id.take()));
                }
                spans.push(styled_span(
                    SpanStyle::class(BRACKET_PAIR_CLASSES[color % 6]),
                    ch.to_string(),
                    None,
                ));
            } else {
                normal.push(ch);
            }
            cur_disp += 1;
        }
    }
    if !normal.is_empty() {
        spans.push(styled_span(style, std::mem::take(&mut normal), id.take()));
    }
    if !marker.is_empty() {
        spans.push(styled_span(
            SpanStyle::class("ws"),
            std::mem::take(&mut marker),
            None,
        ));
    }
    *disp = cur_disp;
}

const BRACKET_PAIR_CLASSES: [&str; 6] =
    ["bp-0", "bp-1", "bp-2", "bp-3", "bp-4", "bp-5"];

/// Bracket-pair colors 1..6 from the active theme with per-kind fallbacks.
fn bracket_pair_colors(theme: &ColorTheme) -> [Rgba; 6] {
    let fallback: [Rgba; 6] = match theme.kind {
        Theme::Light => [
            rgb(0x0431fa),
            rgb(0x319331),
            rgb(0x7b3814),
            rgb(0xbf8803),
            rgb(0x8a2be2),
            rgb(0x008080),
        ],
        Theme::HighContrast => [
            rgb(0xffd700),
            rgb(0xda70d6),
            rgb(0x179fff),
            rgb(0xff8c00),
            rgb(0x87cefa),
            rgb(0xadff2f),
        ],
        _ => [
            rgb(0xffd700),
            rgb(0xda70d6),
            rgb(0x179fff),
            rgb(0xff8c00),
            rgb(0x87cefa),
            rgb(0xadff2f),
        ],
    };
    let mut out = fallback;
    for (i, slot) in out.iter_mut().enumerate() {
        if let Some(c) = theme
            .vars
            .get(&format!("bracket-pair-{}", i + 1))
            .and_then(|s| parse_color(s))
        {
            *slot = c;
        }
    }
    out
}

const BRACKET_LOOKBACK_LINES: usize = 200;
const BRACKET_SCAN_CHAR_LIMIT: usize = 150_000;

/// One matching bracket pair spanning lines, for guide rendering.
struct BracketPairSpan {
    open_line: usize,
    open_col: usize,
    close_line: usize,
    close_col: usize,
    color: usize,
}

/// Bracket pairs discovered in a bounded line window around the viewport.
#[derive(Default)]
struct BracketAnalysis {
    /// Visible line -> sorted `(byte_offset, color_index)` for bracket chars.
    colors: HashMap<usize, Vec<(usize, usize)>>,
    pairs: Vec<BracketPairSpan>,
}

/// Scan a bounded window of lines around `[first_line, last_line]` with a
/// single stack, collecting bracket colors for visible chars and guide spans
/// for pairs intersecting the viewport. Bounded in both lines and chars so a
/// huge file cannot stall a frame.
fn analyze_brackets(
    doc: &TextDocument,
    first_line: usize,
    last_line: usize,
    want_colors: bool,
    want_guides: bool,
) -> BracketAnalysis {
    let mut out = BracketAnalysis::default();
    if !want_colors && !want_guides {
        return out;
    }
    let line_count = doc.line_count();
    if line_count == 0 {
        return out;
    }
    let start_line = first_line.saturating_sub(BRACKET_LOOKBACK_LINES);
    let end_line = (last_line + BRACKET_LOOKBACK_LINES).min(line_count - 1);
    let mut stack: Vec<(usize, usize, char, usize)> = Vec::new();
    let mut scanned = 0usize;
    let mut exhausted = false;
    for line_idx in start_line..=end_line {
        if exhausted {
            break;
        }
        let text = doc.line(line_idx);
        for (col, (byte, ch)) in text.char_indices().enumerate() {
            scanned += 1;
            if scanned > BRACKET_SCAN_CHAR_LIMIT {
                exhausted = true;
                break;
            }
            if col >= 4096 {
                break;
            }
            let open_color = match ch {
                '(' | '[' | '{' => Some(stack.len() % 6),
                _ => None,
            };
            if let Some(color) = open_color {
                if want_colors && line_idx >= first_line && line_idx <= last_line {
                    out.colors
                        .entry(line_idx)
                        .or_default()
                        .push((byte, color));
                }
                stack.push((line_idx, col, ch, color));
            } else if matches!(ch, ')' | ']' | '}') {
                let open = match ch {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                if let Some(&(ol, oc, och, color)) = stack.last() {
                    if och == open {
                        stack.pop();
                        if want_colors && line_idx >= first_line && line_idx <= last_line {
                            out.colors
                                .entry(line_idx)
                                .or_default()
                                .push((byte, color));
                        }
                        if want_guides
                            && ol < line_idx
                            && ol <= last_line
                            && line_idx >= first_line
                        {
                            out.pairs.push(BracketPairSpan {
                                open_line: ol,
                                open_col: oc,
                                close_line: line_idx,
                                close_col: col,
                                color,
                            });
                        }
                    }
                }
            }
        }
    }
    for cols in out.colors.values_mut() {
        cols.sort_unstable_by_key(|&(b, _)| b);
    }
    out
}

const STICKY_SCAN_LINES: usize = 300;
const STICKY_SCAN_CHARS: usize = 96_000;

/// One pinned enclosing-scope header shown at the top of the viewport.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StickyHeader {
    line: usize,
    label: String,
}

/// Collapse a header line to a single-line label capped at 200 characters.
fn sticky_label(line: &str) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for ch in line.trim().chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
        if out.chars().count() >= 200 {
            break;
        }
    }
    out.trim_end().to_string()
}

/// Indentation display column of the next non-empty line after `line_idx`,
/// looking ahead at most `max_scan` lines.
fn sticky_next_non_empty_indent(
    doc: &TextDocument,
    line_idx: usize,
    max_scan: usize,
) -> Option<usize> {
    let line_count = doc.line_count();
    let end = (line_idx + max_scan).min(line_count.saturating_sub(1));
    for idx in line_idx..=end {
        let text = doc.line(idx);
        if !text.trim().is_empty() {
            return Some(leading_indent_display(&text, 512));
        }
    }
    None
}

/// Heuristic scope-header test: an indented block opener. Requires the next
/// non-empty line to be more indented and rejects obvious continuation lines
/// (`foo +`, `let x =`, trailing commas/semicolons).
fn sticky_is_header(line: &str, indent: usize, next_indent: Option<usize>) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Some(next) = next_indent else {
        return false;
    };
    if next <= indent {
        return false;
    }
    let trimmed = trimmed.trim_end();
    if trimmed.ends_with(',')
        || trimmed.ends_with(';')
        || trimmed.ends_with('.')
        || trimmed.ends_with('=')
        || trimmed.ends_with('(')
        || trimmed.ends_with('+')
        || trimmed.ends_with('-')
        || trimmed.ends_with('*')
        || trimmed.ends_with('/')
        || trimmed.ends_with("&&")
        || trimmed.ends_with("||")
    {
        return false;
    }
    if trimmed.ends_with('{') || trimmed.ends_with(':') {
        return true;
    }
    if Workbench::scope_symbol_header(line).is_some() {
        return true;
    }
    let first_word = trimmed
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    matches!(
        first_word,
        "if" | "else"
            | "for"
            | "while"
            | "loop"
            | "match"
            | "switch"
            | "try"
            | "catch"
            | "finally"
            | "do"
            | "with"
            | "mod"
            | "namespace"
            | "class"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "fn"
            | "def"
            | "function"
            | "interface"
    )
}

/// Walk backwards from the visible anchor line collecting enclosing scope
/// headers (outermost first). Bounded by lines and characters scanned so a
/// huge block cannot stall a frame.
fn sticky_headers_for(
    doc: &TextDocument,
    anchor_line: usize,
    anchor_indent: usize,
    max_headers: usize,
) -> Vec<StickyHeader> {
    let mut out: Vec<StickyHeader> = Vec::new();
    let mut target_indent = anchor_indent;
    let mut search = anchor_line;
    let mut scanned_lines = 0usize;
    let mut scanned_chars = 0usize;
    while out.len() < max_headers
        && search > 0
        && scanned_lines < STICKY_SCAN_LINES
        && scanned_chars < STICKY_SCAN_CHARS
    {
        search -= 1;
        scanned_lines += 1;
        let line = doc.line(search);
        scanned_chars += line.len();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = leading_indent_display(&line, 512);
        if indent >= target_indent {
            continue;
        }
        let next_indent = sticky_next_non_empty_indent(doc, search + 1, 8);
        if sticky_is_header(&line, indent, next_indent) {
            out.push(StickyHeader {
                line: search,
                label: sticky_label(&line),
            });
            target_indent = indent;
        }
    }
    out.reverse();
    out
}

/// Display column of raw column `col` measured from the start of the row
/// segment (tabs expand from the segment start, matching wrap layout).
fn segment_disp(rv: &RowView, col: usize) -> usize {
    let target = col.clamp(rv.start_col, rv.end_col);
    let mut disp = 0usize;
    let mut idx = 0usize;
    for ch in rv.text.chars() {
        if idx >= target {
            break;
        }
        if idx >= rv.start_col {
            if ch == '\t' {
                disp += TAB_WIDTH - (disp % TAB_WIDTH);
            } else {
                disp += 1;
            }
        }
        idx += 1;
    }
    disp
}

/// Shift a recorded cursor position after inserting `text` at `at` (used to
/// keep multi-cursor results correct while edits are applied bottom-up).
fn shift_position_insert(pos: &mut Position, at: Position, text: &str) {
    let nl_count = text.chars().filter(|c| *c == '\n').count();
    if nl_count == 0 {
        let len = text.chars().count();
        if pos.line == at.line && pos.col >= at.col {
            pos.col += len;
        }
    } else if pos.line == at.line && pos.col >= at.col {
        let last_len = text.chars().rev().take_while(|c| *c != '\n').count();
        let delta = pos.col - at.col;
        pos.line = at.line + nl_count;
        pos.col = last_len + delta;
    } else if pos.line > at.line {
        pos.line += nl_count;
    }
}

/// Shift a recorded cursor position after deleting `[start, end)`.
fn shift_position_delete(pos: &mut Position, start: Position, end: Position) {
    if start == end || *pos < start {
        return;
    }
    if *pos <= end {
        *pos = start;
        return;
    }
    if pos.line == end.line {
        pos.line = start.line;
        pos.col = start.col + (pos.col - end.col);
    } else if pos.line > end.line {
        pos.line -= end.line - start.line;
    }
}

/// Shift a recorded cursor position after replacing `[start, end)` with
/// `text`.
fn shift_position_edit(pos: &mut Position, start: Position, end: Position, text: &str) {
    shift_position_delete(pos, start, end);
    shift_position_insert(pos, start, text);
}

#[derive(Clone, Copy)]
struct MultiRange {
    start: Position,
    end: Position,
    is_primary: bool,
}

/// Collect the primary selection, extra selections, and point cursors into
/// sorted, non-overlapping ranges. Overlapping ranges merge so a single edit
/// can never be applied twice to the same text.
fn collect_multi_ranges(open: &OpenDoc) -> Vec<MultiRange> {
    let mut raw: Vec<MultiRange> = Vec::new();
    let (primary_start, primary_end) = open.doc.selection.normalized();
    raw.push(MultiRange {
        start: primary_start,
        end: primary_end,
        is_primary: true,
    });
    for selection in &open.extra_selections {
        let (start, end) = selection.normalized();
        raw.push(MultiRange {
            start,
            end,
            is_primary: false,
        });
    }
    for &pos in &open.extra_cursors {
        raw.push(MultiRange {
            start: pos,
            end: pos,
            is_primary: false,
        });
    }
    for range in &mut raw {
        let start = open.doc.clamp_pos(range.start);
        let end = open.doc.clamp_pos(range.end);
        if start <= end {
            range.start = start;
            range.end = end;
        } else {
            range.start = end;
            range.end = start;
        }
    }
    raw.sort_by_key(|r| (r.start, r.end));
    let mut merged: Vec<MultiRange> = Vec::with_capacity(raw.len());
    for range in raw {
        if let Some(previous) = merged.last_mut() {
            let overlaps = range.start < previous.end || range.start == previous.start;
            let touches_point = range.start == previous.end
                && (previous.start == previous.end || range.start == range.end);
            if overlaps || touches_point {
                if range.end > previous.end {
                    previous.end = range.end;
                }
                previous.is_primary |= range.is_primary;
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

/// Deduplicate multi-cursor results, restore the primary cursor, and store
/// the remaining positions as extra cursors. Selected ranges collapse to
/// insertion points after an edit.
pub(super) fn finish_multi_cursors(
    open: &mut OpenDoc,
    mut results: Vec<(Position, bool)>,
    fallback_primary: Position,
) {
    results.sort_by_key(|(p, _)| (p.line, p.col));
    let mut primary_final = results
        .iter()
        .find(|(_, is_primary)| *is_primary)
        .map(|(p, _)| *p)
        .unwrap_or(fallback_primary);
    let mut extras: Vec<Position> = Vec::new();
    for (p, is_primary) in results {
        if is_primary {
            primary_final = p;
        } else if p != primary_final && !extras.contains(&p) {
            extras.push(p);
        }
    }
    extras.retain(|p| *p != primary_final);
    open.doc.set_cursor(primary_final, false);
    open.extra_cursors = extras;
    open.extra_selections.clear();
}

/// Apply a cursor motion to one selection/cursor state, matching the editor's
/// single-cursor collapse and selection-extension semantics.
fn move_multi_selection(
    doc: &TextDocument,
    selection: Selection,
    motion: Motion,
    extend: bool,
) -> Selection {
    if !extend {
        if !selection.is_empty()
            && matches!(
                motion,
                Motion::Left | Motion::Right | Motion::Up | Motion::Down
            )
        {
            let (start, end) = selection.normalized();
            let target = match motion {
                Motion::Left | Motion::Up => start,
                Motion::Right | Motion::Down => end,
                _ => unreachable!(),
            };
            return Selection::new(target);
        }
        let (target, _) = doc.motion_target(selection.cursor, motion, None);
        return Selection::new(target);
    }
    let anchor = if selection.is_empty() {
        selection.cursor
    } else {
        selection.anchor
    };
    let (target, _) = doc.motion_target(selection.cursor, motion, None);
    Selection::between(anchor, target)
}

fn token_class(kind: TokenKind) -> &'static str {
    match kind {
        TokenKind::Plain => "tk-plain",
        TokenKind::Comment => "tk-comment",
        TokenKind::Keyword => "tk-keyword",
        TokenKind::Control => "tk-control",
        TokenKind::Type => "tk-type",
        TokenKind::Function => "tk-function",
        TokenKind::Macro => "tk-macro",
        TokenKind::String => "tk-string",
        TokenKind::Number => "tk-number",
        TokenKind::Operator => "tk-operator",
        TokenKind::Punctuation => "tk-punctuation",
        TokenKind::Property => "tk-property",
        TokenKind::Tag => "tk-tag",
        TokenKind::Attribute => "tk-attribute",
        TokenKind::Constant => "tk-constant",
        TokenKind::Variable => "tk-variable",
        TokenKind::Heading => "tk-heading",
        TokenKind::Link => "tk-link",
        TokenKind::Emphasis => "tk-emphasis",
    }
}

/// Style group for adjacent tokens that share the same color in every theme,
/// plus optional semantic-token modifier classes. A style with neither class
/// nor modifiers uses `.code-line`'s own color and is emitted as a bare run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpanStyle {
    class: Option<&'static str>,
    modifiers: u16,
}

impl SpanStyle {
    const INHERIT: Self = Self {
        class: None,
        modifiers: 0,
    };

    const fn class(class: &'static str) -> Self {
        Self {
            class: Some(class),
            modifiers: 0,
        }
    }

    fn with_modifiers(self, modifiers: u16) -> Self {
        Self { modifiers, ..self }
    }

    fn class_string(self) -> String {
        let mut out = String::new();
        if let Some(class) = self.class {
            out.push_str(class);
        }
        for (bit, class) in SEMANTIC_MODIFIER_CLASSES {
            if self.modifiers & bit == 0 {
                continue;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(class);
        }
        out
    }
}

fn token_style(kind: TokenKind) -> SpanStyle {
    match kind {
        TokenKind::Operator | TokenKind::Punctuation => SpanStyle::INHERIT,
        TokenKind::Function | TokenKind::Macro => SpanStyle::class("tk-function"),
        TokenKind::Property | TokenKind::Variable => SpanStyle::class("tk-property"),
        TokenKind::Constant | TokenKind::Link => SpanStyle::class("tk-constant"),
        _ => SpanStyle::class(token_class(kind)),
    }
}

fn styled_span(style: SpanStyle, expanded: String, id: Option<String>) -> AnyElement {
    if style.modifiers == 0 {
        return match (id, style.class) {
            (Some(id), Some(class)) => {
                span().id(id).class(class).child(expanded).into_any_element()
            }
            (Some(id), None) => span().id(id).child(expanded).into_any_element(),
            (None, Some(class)) => span().class(class).child(expanded).into_any_element(),
            (None, None) => expanded.into_any_element(),
        };
    }
    let class = style.class_string();
    match id {
        Some(id) => span().id(id).class(class).child(expanded).into_any_element(),
        None => span().class(class).child(expanded).into_any_element(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LineRun {
    start: usize,
    end: usize,
    style: SpanStyle,
    /// Index of the semantic token that overrode this run, if any.
    sem: Option<usize>,
}

/// Merge syntax-token runs with semantic-token overlays clipped to the visible
/// row byte range `[start_byte, end_byte)`. Semantic tokens always win.
pub(super) fn inlay_width(hint: &InlayHintSpan) -> usize {
    hint.label.chars().count()
        + usize::from(hint.padding_left)
        + usize::from(hint.padding_right)
}

fn code_lens_width(lens: &CodeLensSpan) -> usize {
    if lens.command.is_empty() {
        return 0;
    }
    // "▶ " + title + one-cell gap between lenses.
    lens.title.chars().count() + 3
}

fn code_lens_shift(lenses: &[CodeLensSpan], rv: &RowView) -> usize {
    if rv.start_col == 0 {
        lenses.iter().map(code_lens_width).sum()
    } else {
        0
    }
}

fn code_lens_shift_total(lenses: &[CodeLensSpan]) -> usize {
    lenses.iter().map(code_lens_width).sum()
}

/// Approximate display-cell shift contributed by inlay hints before `col`
/// within a wrapped row segment starting at `start_col`.
fn inlay_shift_before(hints: &[InlayHintSpan], start_col: usize, col: usize) -> usize {
    hints
        .iter()
        .filter(|hint| hint.col >= start_col && hint.col < col)
        .map(inlay_width)
        .sum()
}

fn emit_inlay_hint(
    spans: &mut Vec<AnyElement>,
    disp: &mut usize,
    group: usize,
    row: usize,
    line: usize,
    idx: usize,
    hint: &InlayHintSpan,
    cx: &mut Context<Workbench>,
) {
    let mut class = String::from("inlay-hint");
    match hint.kind {
        Some(1) => class.push_str(" inlay-type"),
        Some(2) => class.push_str(" inlay-parameter"),
        _ => {}
    }
    if hint.padding_left {
        class.push_str(" inlay-pad-left");
    }
    if hint.padding_right {
        class.push_str(" inlay-pad-right");
    }
    let actionable = !hint.text_edits.is_empty()
        || hint.command.is_some()
        || hint.data.is_some();
    if actionable {
        class.push_str(" inlay-actionable");
    }
    let id = if group == 0 {
        format!("inlay-hint-{}-{}", row, idx)
    } else {
        format!("inlay-hint-{}-{}-g{}", row, idx, group)
    };
    let mut hint_el = span()
        .id(id)
        .class(class)
        .child(hint.label.clone());
    if !hint.tooltip.is_empty() {
        hint_el = hint_el.title(hint.tooltip.clone());
    }
    if actionable {
        hint_el = hint_el.on_click(cx.listener(move |this, _, window, cx| {
            cx.stop_propagation();
            this.focus = FocusArea::Editor;
            this.activate_inlay_hint(line, idx, window, cx);
        }));
    }
    spans.push(hint_el.into_any_element());
    *disp += inlay_width(hint);
}

fn build_line_runs(
    syntax: &[Token],
    semantic: &[SemanticTokenSpan],
    start_byte: usize,
    end_byte: usize,
    line: usize,
) -> Vec<LineRun> {
    let mut base: Vec<(usize, usize, SpanStyle)> = Vec::new();
    let mut cursor = start_byte;
    for tok in syntax {
        let ts = tok.start.max(start_byte).min(end_byte);
        let te = tok.end.min(end_byte).max(ts);
        if te <= ts {
            continue;
        }
        if ts > cursor {
            base.push((cursor, ts, SpanStyle::INHERIT));
        }
        let s = ts.max(cursor);
        if te > s {
            base.push((s, te, token_style(tok.kind)));
        }
        cursor = cursor.max(te);
    }
    if cursor < end_byte {
        base.push((cursor, end_byte, SpanStyle::INHERIT));
    }

    let mut boundaries: Vec<usize> = vec![start_byte, end_byte];
    for &(s, e, _) in &base {
        if s > start_byte && s < end_byte {
            boundaries.push(s);
        }
        if e > start_byte && e < end_byte {
            boundaries.push(e);
        }
    }
    let mut clipped_semantic: Vec<(usize, usize, SpanStyle, usize)> = Vec::new();
    for (idx, span) in semantic.iter().enumerate() {
        if span.line != line {
            continue;
        }
        let ts = span.start.max(start_byte).min(end_byte);
        let te = span.end.min(end_byte).max(ts);
        if te <= ts {
            continue;
        }
        clipped_semantic.push((
            ts,
            te,
            token_style(span.kind).with_modifiers(span.modifiers),
            idx,
        ));
        boundaries.push(ts);
        boundaries.push(te);
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut runs: Vec<LineRun> = Vec::new();
    let mut base_idx = 0usize;
    for interval in boundaries.windows(2) {
        let s = interval[0];
        let e = interval[1];
        if e <= s {
            continue;
        }
        while base_idx < base.len() && base[base_idx].1 <= s {
            base_idx += 1;
        }
        let base_style = base
            .get(base_idx)
            .filter(|seg| seg.0 <= s && seg.1 >= e)
            .map(|seg| seg.2)
            .unwrap_or(SpanStyle::INHERIT);
        let sem_match = clipped_semantic
            .iter()
            .rev()
            .find(|(ss, se, _, _)| *ss <= s && *se >= e);
        let (style, sem_id) = match sem_match {
            Some((_, _, style, idx)) => (*style, Some(*idx)),
            None => (base_style, None),
        };
        if let Some(last) = runs.last_mut() {
            if last.end == s && last.style == style && last.sem == sem_id {
                last.end = e;
                continue;
            }
        }
        runs.push(LineRun {
            start: s,
            end: e,
            style,
            sem: sem_id,
        });
    }
    runs
}

/// Minimap bar colors derived from the active color theme's token variables.
/// Single structural bar per line for `editor.minimap.renderCharacters=false`.
fn minimap_block_bars(line: &str, row: usize, out: &mut Vec<super::MinimapBar>) {
    const SCALE: f32 = 0.72;
    let trimmed = line.trim_start();
    if trimmed.is_empty() {
        return;
    }
    let lead = line.len() - trimmed.len();
    let width = (trimmed.chars().take(88).count() as f32 * SCALE).max(1.0);
    out.push(super::MinimapBar {
        row,
        x: lead as f32 * SCALE,
        width,
        kind: 0,
    });
}

fn minimap_colors(theme: &ColorTheme) -> [Rgba; 6] {
    let fallback = |key: &str| -> Rgba {
        match (theme.kind, key) {
            (Theme::Light, "comment") => rgb(0x008000),
            (Theme::Light, "keyword") => rgb(0x0000ff),
            (Theme::Light, "string") => rgb(0xa31515),
            (Theme::Light, "number") => rgb(0x098658),
            (Theme::Light, "function") => rgb(0x795e26),
            (Theme::Light, _) => rgb(0x6f6f6f),
            (Theme::HighContrast, "comment") => rgb(0x7ca668),
            (Theme::HighContrast, "keyword") => rgb(0x569cd6),
            (Theme::HighContrast, "string") => rgb(0xce9178),
            (Theme::HighContrast, "number") => rgb(0xb5cea8),
            (Theme::HighContrast, "function") => rgb(0xdcdcaa),
            (Theme::HighContrast, _) => rgb(0xd4d4d4),
            (_, "comment") => rgb(0x6a9955),
            (_, "keyword") => rgb(0x569cd6),
            (_, "string") => rgb(0xce9178),
            (_, "number") => rgb(0xb5cea8),
            (_, "function") => rgb(0xdcdcaa),
            (_, _) => rgb(0x9d9d9d),
        }
    };
    let color = |var: &str, key: &str| -> Rgba {
        theme
            .vars
            .get(var)
            .and_then(|s| parse_color(s))
            .unwrap_or_else(|| fallback(key))
    };
    [
        color("fg-dim", "plain").opacity(0.48),
        color("tk-comment", "comment").opacity(0.62),
        color("tk-keyword", "keyword").opacity(0.68),
        color("tk-string", "string").opacity(0.64),
        color("tk-number", "number").opacity(0.64),
        color("tk-function", "function").opacity(0.66),
    ]
}

/// True for words that should be highlighted like keywords in the minimap.
fn minimap_keyword(word: &str) -> bool {
    matches!(
        word,
        "as" | "async" | "await" | "break" | "case" | "catch" | "class" | "const"
            | "continue" | "def" | "default" | "do" | "else" | "enum" | "export" | "extends"
            | "false" | "finally" | "fn" | "for" | "from" | "fun" | "func" | "function"
            | "if" | "impl" | "import" | "in" | "interface" | "is" | "lambda" | "let"
            | "loop" | "match" | "mod" | "mut" | "new" | "nil" | "none" | "None" | "not"
            | "null" | "or" | "package" | "pass" | "pub" | "public" | "raise" | "return"
            | "select" | "static" | "struct" | "super" | "switch" | "this" | "throw"
            | "trait" | "true" | "True" | "False" | "try" | "type" | "typeof" | "union"
            | "unsafe" | "use" | "var" | "void" | "where" | "while" | "with" | "yield"
    )
}

/// Bounded, allocation-light syntax-colour runs for one minimap line.
///
/// The minimap shows at most 88 columns per sampled line, so lexing those
/// columns directly is far cheaper than driving the full TextMate parser for
/// hundreds of non-adjacent lines (which also used to invalidate/resync its
/// parse cache on every edit).
fn minimap_line_bars(line: &str, lang: Language, row: usize, out: &mut Vec<super::MinimapBar>) {
    if lang == Language::Plain {
        return;
    }
    const MINIMAP_COLS: usize = 88;
    const SCALE: f32 = 0.72;
    const MAX_BARS: usize = 28;

    let line_comment = lang.line_comment().unwrap_or("");
    let hash_comments = line_comment.starts_with('#');
    let dash_comments = line_comment.starts_with("--");
    let angle_comments = matches!(lang, Language::Html | Language::Xml);

    let mut bars = 0usize;
    let mut push = |out: &mut Vec<super::MinimapBar>, kind: u8, start: usize, end: usize| {
        if end <= start || bars >= MAX_BARS {
            return;
        }
        out.push(super::MinimapBar {
            row,
            x: start as f32 * SCALE,
            width: ((end - start) as f32 * SCALE).max(1.0),
            kind,
        });
        bars += 1;
    };

    let mut chars = line.chars().take(MINIMAP_COLS).enumerate().peekable();
    let mut expect_name = false;
    while let Some((col, ch)) = chars.next() {
        if ch.is_whitespace() {
            expect_name = false;
            continue;
        }
        let next = chars.peek().map(|&(_, c)| c);
        let comment = (ch == '/' && (next == Some('/') || next == Some('*')))
            || (hash_comments && ch == '#')
            || (dash_comments && ch == '-' && next == Some('-'))
            || (angle_comments && ch == '<' && next == Some('!'));
        if comment {
            let end = chars.last().map(|(c, _)| c + 1).unwrap_or(col + 1);
            push(out, 1, col, end);
            break;
        }
        if ch == '"' || ch == '\'' || ch == '`' {
            let quote = ch;
            let mut end = col + 1;
            let mut escaped = false;
            for (c, n) in chars.by_ref() {
                end = c + 1;
                if escaped {
                    escaped = false;
                } else if n == '\\' {
                    escaped = true;
                } else if n == quote {
                    break;
                }
            }
            push(out, 3, col, end);
            expect_name = false;
            continue;
        }
        if ch.is_ascii_digit() {
            let mut end = col + 1;
            while let Some(&(c, n)) = chars.peek() {
                if n.is_ascii_alphanumeric() || n == '_' || n == '.' {
                    end = c + 1;
                    chars.next();
                } else {
                    break;
                }
            }
            push(out, 4, col, end);
            expect_name = false;
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let mut word = [0u8; 32];
            let mut word_len = 0usize;
            let mut overflow = false;
            let mut push_word = |n: char| {
                if (n.is_ascii_alphanumeric() || n == '_') && !overflow {
                    if word_len < word.len() {
                        word[word_len] = n as u8;
                        word_len += 1;
                    } else {
                        overflow = true;
                    }
                } else {
                    overflow = true;
                }
            };
            push_word(ch);
            let mut end = col + 1;
            while let Some(&(c, n)) = chars.peek() {
                if n.is_alphanumeric() || n == '_' {
                    push_word(n);
                    end = c + 1;
                    chars.next();
                } else {
                    break;
                }
            }
            let word = if overflow {
                ""
            } else {
                std::str::from_utf8(&word[..word_len]).unwrap_or("")
            };
            let kind = if expect_name {
                expect_name = false;
                5
            } else if minimap_keyword(word) {
                expect_name = matches!(
                    word,
                    "def" | "class" | "fn" | "struct" | "enum" | "trait" | "impl"
                        | "function" | "func" | "fun" | "interface" | "type"
                );
                2
            } else {
                5
            };
            push(out, kind, col, end);
            continue;
        }
        expect_name = false;
        // Punctuation/operators are drawn as plain text runs only when they
        // start a new visual segment; skipping them keeps the minimap sparse
        // like VS Code's sampled rows.
    }
}

/// Control keys that belong to the terminal (SIGINT, kill line, word delete,
/// copy/paste) rather than to the global keymap.
fn terminal_preempts_keymap(e: &KeyDownEvent) -> bool {
    let key = e.keystroke.key.to_ascii_lowercase();
    let mods = &e.keystroke.modifiers;
    if mods.control && mods.shift && matches!(key.as_str(), "c" | "v") {
        return true;
    }
    if mods.shift && key == "insert" {
        return true;
    }
    if mods.control && key == "insert" {
        return true;
    }
    if mods.control && !mods.alt && !mods.shift {
        return matches!(
            key.as_str(),
            "a" | "c" | "d" | "e" | "k" | "l" | "u" | "v" | "w" | "z"
        );
    }
    false
}

impl Workbench {
    // ---- key dispatch -----------------------------------------------------

    pub(crate) fn handle_key(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.with_cursor_history(|this| this.handle_key_inner(e, window, cx));
    }

    fn handle_key_inner(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.keybinding_recording.is_some() {
            self.keybinding_record_key(e, cx);
            return;
        }
        match &self.overlay {
            Overlay::Palette(_) => {
                self.palette_key(e, window, cx);
                return;
            }
            Overlay::Input(_) => {
                self.input_key(e, window, cx);
                return;
            }
            Overlay::Confirm(_) => {
                self.confirm_key(e, window, cx);
                return;
            }
            Overlay::ExtPick(_) => {
                self.ext_pick_key(e, window, cx);
                return;
            }
            Overlay::ExtInput(_) => {
                self.ext_input_key(e, window, cx);
                return;
            }
            Overlay::None => {}
        }
        if self.context_menu.is_some() {
            if e.keystroke.key == "Escape" {
                self.context_menu = None;
                cx.notify();
                return;
            }
            self.context_menu = None;
        }
        if self.output_channel_menu_open {
            self.output_channel_menu_open = false;
            if e.keystroke.key == "Escape" {
                cx.notify();
                return;
            }
        }
        if self.notification_center.open {
            self.notification_center.open = false;
            if e.keystroke.key == "Escape" {
                cx.notify();
                return;
            }
        }
        if self.menu.is_some() {
            if e.keystroke.key == "Escape" {
                self.menu = None;
                cx.notify();
                return;
            }
            self.menu = None;
        }
        if self.editor_tab_menu.is_some() {
            if e.keystroke.key == "Escape" {
                self.editor_tab_menu = None;
                cx.notify();
                return;
            }
            self.editor_tab_menu = None;
        }

        if self.lsp_cancel_hover() && e.keystroke.key == "Escape" {
            cx.notify();
            return;
        }
        if self.completion.is_some() && self.completion_key(e, cx) {
            return;
        }
        if self.signature_help.is_some() && self.signature_help_key(e, cx) {
            return;
        }
        if self.focus == FocusArea::Editor && self.inline_completion.is_some() {
            let mods = &e.keystroke.modifiers;
            let plain = !mods.control && !mods.alt && !mods.shift;
            match e.keystroke.key.as_str() {
                "Tab" if plain => {
                    if self.accept_inline_completion(cx) {
                        return;
                    }
                }
                "Escape" if plain => {
                    if self.reject_inline_completion() {
                        cx.notify();
                        return;
                    }
                }
                _ => {}
            }
        }
        if self.focus == FocusArea::DebugConsole
            && self.debug.console_completions.is_some()
            && self.debug_console_completion_key(e, cx)
        {
            return;
        }
        if (self.signature_help.is_some() || self.signature_help_pending)
            && e.keystroke.key == "Escape"
        {
            self.signature_help = None;
            self.signature_help_pending = false;
            cx.notify();
            return;
        }
        if self.terminal_search.open && self.focus != FocusArea::Terminal {
            self.terminal_search.open = false;
        }
        if self.focus == FocusArea::Terminal {
            if self.terminal_search.open {
                self.terminal_search_key(e, window, cx);
                return;
            }
            let mods = &e.keystroke.modifiers;
            if mods.control
                && !mods.alt
                && !mods.shift
                && e.keystroke.key.eq_ignore_ascii_case("f")
            {
                self.open_terminal_search(cx);
                return;
            }
        }
        if self.focus == FocusArea::Terminal && terminal_preempts_keymap(e) {
            self.terminal_key(e, window, cx);
            return;
        }
        if self.try_keymap(e, window, cx) {
            return;
        }

        match self.focus {
            FocusArea::Find => self.find_key(e, window, cx),
            FocusArea::Search => self.search_key(e, window, cx),
            FocusArea::Explorer => self.explorer_key(e, window, cx),
            FocusArea::Terminal => self.terminal_key(e, window, cx),
            FocusArea::DebugConsole => self.debug_console_key(e, window, cx),
            FocusArea::Chat => self.chat_key(e, window, cx),
            FocusArea::ScmInput => self.scm_key(e, window, cx),
            FocusArea::Settings => self.settings_key(e, cx),
            FocusArea::Keybindings => self.keybindings_key(e, cx),
            FocusArea::Diff => self.diff_key(e, cx),
            FocusArea::Merge => self.merge_key(e, cx),
            FocusArea::ExtensionsSearch => self.extensions_search_key(e, window, cx),
            FocusArea::Editor => self.editor_key(e, window, cx),
            _ => {}
        }
    }

    /// Resolve the key against the keymap (defaults + user keybindings,
    /// including chord sequences and `when` contexts). Returns true when the
    /// key was consumed.
    fn try_keymap(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mods = &e.keystroke.modifiers;
        // Shift+Tab can arrive as ISO_Left_Tab/BackTab (with or without the
        // shift modifier set), which normalizes to "tab" + shift.
        let chord = Chord {
            key: normalize_key(&e.keystroke.key),
            ctrl: mods.control,
            shift: mods.shift
                || matches!(e.keystroke.key.as_str(), "ISO_Left_Tab" | "BackTab"),
            alt: mods.alt,
        };
        let is_fn_key = chord.key.len() >= 2
            && chord.key.len() <= 3
            && chord.key.starts_with('f')
            && chord.key[1..].chars().all(|c| c.is_ascii_digit());
        let modified = chord.ctrl || chord.alt || is_fn_key;
        if self.pending_chords.is_empty() && !modified && self.focus != FocusArea::Editor {
            return false;
        }
        let mut seq = std::mem::take(&mut self.pending_chords);
        seq.push(chord);
        let ctx = self.key_context();
        match self.keymap.lookup(&seq, &ctx) {
            Lookup::Exact(cmd) => {
                self.pending_chords.clear();
                if self.extension_command_enabled(&cmd, &ctx) {
                    self.execute_command(&cmd, window, cx);
                }
                true
            }
            Lookup::Prefix => {
                self.pending_chords = seq;
                self.status_message = Some("Waiting for second key chord...".into());
                cx.notify();
                true
            }
            Lookup::None => {
                if seq.len() > 1 {
                    // The pending prefix did not lead to a binding; try the
                    // current key on its own and let the focused area handle
                    // it if it is not bound.
                    self.pending_chords.clear();
                    let single = vec![seq[1].clone()];
                    match self.keymap.lookup(&single, &ctx) {
                        Lookup::Exact(cmd) => {
                            if self.extension_command_enabled(&cmd, &ctx) {
                                self.execute_command(&cmd, window, cx);
                            }
                            return true;
                        }
                        Lookup::Prefix => {
                            self.pending_chords = single;
                            self.status_message =
                                Some("Waiting for second key chord...".into());
                            cx.notify();
                            return true;
                        }
                        Lookup::None => {}
                    }
                }
                false
            }
        }
    }

    fn page_lines(&self) -> usize {
        ((self.geom.vp_h / LINE_H).floor() as usize)
            .saturating_sub(1)
            .max(1)
    }

    pub(crate) fn editor_motion(&mut self, motion: Motion, extend: bool) {
        if let Some(open) = self.active_doc_mut() {
            if !open.has_multi_cursor() {
                open.doc.move_cursor(motion, extend);
            } else {
                let primary =
                    move_multi_selection(&open.doc, open.doc.selection, motion, extend);
                let mut extra_selections: Vec<Selection> =
                    Vec::with_capacity(open.extra_selections.len());
                let mut extra_cursors: Vec<Position> =
                    Vec::with_capacity(open.extra_cursors.len());
                let mut emit_extra = |moved: Selection| {
                    if moved == primary {
                        return;
                    }
                    if moved.is_empty() {
                        if !extra_cursors.contains(&moved.cursor) {
                            extra_cursors.push(moved.cursor);
                        }
                    } else if !extra_selections.contains(&moved) {
                        extra_selections.push(moved);
                    }
                };
                let extras = std::mem::take(&mut open.extra_selections);
                for selection in extras {
                    emit_extra(move_multi_selection(
                        &open.doc, selection, motion, extend,
                    ));
                }
                let cursors = std::mem::take(&mut open.extra_cursors);
                for cursor in cursors {
                    emit_extra(move_multi_selection(
                        &open.doc,
                        Selection::new(cursor),
                        motion,
                        extend,
                    ));
                }
                if primary.is_empty() {
                    if let Some(index) = extra_cursors
                        .iter()
                        .position(|cursor| *cursor == primary.cursor)
                    {
                        extra_cursors.remove(index);
                    }
                }
                open.doc.set_selection(primary.anchor, primary.cursor);
                open.extra_selections = extra_selections;
                open.extra_cursors = extra_cursors;
            }
        }
        self.signature_help = None;
        self.signature_help_pending = false;
        self.ensure_cursor_visible();
    }

    pub(super) fn multi_insert_text(&mut self, text: &str) {
        self.multi_replace_text(text, true);
    }

    /// Replace every multi-cursor range with `text` as one undo step. In the
    /// single-cursor case, `type_single_char` preserves auto-closing pair
    /// behavior for typed input; paste always inserts verbatim.
    fn multi_replace_text(&mut self, text: &str, type_single_char: bool) {
        let Some(open) = self.active_doc_mut() else { return };
        if !open.has_multi_cursor() {
            if type_single_char && text.chars().count() == 1 {
                open.doc.type_char(text.chars().next().unwrap());
            } else {
                open.doc.insert_text(text);
            }
            return;
        }
        if text.is_empty() {
            return;
        }
        let fallback = open.doc.cursor();
        let before = open.doc.selection;
        let undo_marker = open.doc.undo_revision_marker();
        let ranges = collect_multi_ranges(open);
        let mut results: Vec<(Position, bool)> = Vec::with_capacity(ranges.len());
        for range in ranges.iter().rev().copied() {
            let MultiRange { start, end, is_primary } = range;
            open.doc.set_selection(start, end);
            open.doc.insert_text(text);
            let after = open.doc.cursor();
            for (r, _) in results.iter_mut() {
                shift_position_edit(r, start, end, text);
            }
            results.push((after, is_primary));
        }
        finish_multi_cursors(open, results, fallback);
        open.doc.merge_undo_since(undo_marker, before);
    }

    /// Text for Copy/Cut. Multiple selections are joined in document order
    /// with newlines, matching VS Code; point cursors contribute nothing.
    pub(super) fn editor_copy_text(&mut self) -> String {
        let Some(open) = self.active_doc() else {
            return String::new();
        };
        if !open.has_multi_cursor() {
            return open.doc.selected_text();
        }
        let ranges = collect_multi_ranges(open);
        let mut text = String::new();
        for range in ranges {
            if range.start == range.end {
                continue;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&open.doc.slice(range.start, range.end));
        }
        text
    }

    /// Cut every selected range as one undoable edit, returning the combined
    /// text for the clipboard. Empty selections are untouched.
    pub(super) fn editor_cut_text(&mut self) -> String {
        let Some(open) = self.active_doc_mut() else {
            return String::new();
        };
        if !open.has_multi_cursor() {
            return open.doc.delete_selection();
        }
        let ranges = collect_multi_ranges(open);
        if !ranges.iter().any(|r| r.start != r.end) {
            return String::new();
        }
        let mut text = String::new();
        for range in &ranges {
            if range.start == range.end {
                continue;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&open.doc.slice(range.start, range.end));
        }
        let fallback = open.doc.cursor();
        let before = open.doc.selection;
        let undo_marker = open.doc.undo_revision_marker();
        let mut results: Vec<(Position, bool)> = Vec::with_capacity(ranges.len());
        for range in ranges.iter().rev().copied() {
            let MultiRange { start, end, is_primary } = range;
            if start == end {
                results.push((start, is_primary));
                continue;
            }
            open.doc.set_selection(start, end);
            open.doc.delete_selection();
            let after = open.doc.cursor();
            for (r, _) in results.iter_mut() {
                shift_position_delete(r, start, end);
            }
            results.push((after, is_primary));
        }
        finish_multi_cursors(open, results, fallback);
        open.doc.merge_undo_since(undo_marker, before);
        text
    }

    /// Paste clipboard text into every cursor/selection as one undo step.
    pub(super) fn editor_paste_text(&mut self, text: &str) {
        self.multi_replace_text(text, false);
    }

    fn multi_delete_backward(&mut self) {
        let Some(open) = self.active_doc_mut() else { return };
        if !open.has_multi_cursor() {
            open.doc.delete_backward();
            return;
        }
        let fallback = open.doc.cursor();
        let before = open.doc.selection;
        let undo_marker = open.doc.undo_revision_marker();
        let ranges = collect_multi_ranges(open);
        let mut results: Vec<(Position, bool)> = Vec::with_capacity(ranges.len());
        for range in ranges.iter().rev().copied() {
            let MultiRange { start, end, is_primary } = range;
            let before_line_len = if start == end && start.col > 0 {
                Some(open.doc.line_len(start.line))
            } else {
                None
            };
            open.doc.set_selection(start, end);
            open.doc.delete_backward();
            let after = open.doc.cursor();
            let (del_start, del_end) = if start != end {
                (start, end)
            } else if let Some(before_len) = before_line_len {
                // Backspace between an empty auto-closing pair deletes both
                // characters; account for the extra char when shifting lower
                // results.
                let mut del_end = start;
                if after.line == start.line
                    && after.col + 1 == start.col
                    && open.doc.line_len(start.line) + 2 == before_len
                {
                    del_end = Position::new(start.line, start.col + 1);
                }
                (after, del_end)
            } else {
                (after, start)
            };
            if del_start != del_end {
                for (r, _) in results.iter_mut() {
                    shift_position_delete(r, del_start, del_end);
                }
            }
            results.push((after, is_primary));
        }
        finish_multi_cursors(open, results, fallback);
        open.doc.merge_undo_since(undo_marker, before);
    }

    fn multi_delete_forward(&mut self) {
        let Some(open) = self.active_doc_mut() else { return };
        if !open.has_multi_cursor() {
            open.doc.delete_forward();
            return;
        }
        let fallback = open.doc.cursor();
        let before = open.doc.selection;
        let undo_marker = open.doc.undo_revision_marker();
        let ranges = collect_multi_ranges(open);
        let mut results: Vec<(Position, bool)> = Vec::with_capacity(ranges.len());
        for range in ranges.iter().rev().copied() {
            let MultiRange { start, end, is_primary } = range;
            let (del_start, del_end) = if start != end {
                (start, end)
            } else {
                let line_len = open.doc.line_len(start.line);
                let line_count = open.doc.line_count();
                let end = if start.col < line_len {
                    Position::new(start.line, start.col + 1)
                } else if start.line + 1 < line_count {
                    Position::new(start.line + 1, 0)
                } else {
                    start
                };
                (start, end)
            };
            open.doc.set_selection(start, end);
            open.doc.delete_forward();
            let after = open.doc.cursor();
            if del_start != del_end {
                for (r, _) in results.iter_mut() {
                    shift_position_delete(r, del_start, del_end);
                }
            }
            results.push((after, is_primary));
        }
        finish_multi_cursors(open, results, fallback);
        open.doc.merge_undo_since(undo_marker, before);
    }

    fn multi_delete_word_backward(&mut self) {
        let Some(open) = self.active_doc_mut() else { return };
        if !open.has_multi_cursor() {
            open.doc.delete_word_backward();
            return;
        }
        let fallback = open.doc.cursor();
        let before = open.doc.selection;
        let undo_marker = open.doc.undo_revision_marker();
        let ranges = collect_multi_ranges(open);
        let mut results: Vec<(Position, bool)> = Vec::with_capacity(ranges.len());
        for range in ranges.iter().rev().copied() {
            let MultiRange { start, end, is_primary } = range;
            open.doc.set_selection(start, end);
            open.doc.delete_word_backward();
            let after = open.doc.cursor();
            let del_start = after;
            let del_end = if start != end { end } else { start };
            if del_start != del_end {
                for (r, _) in results.iter_mut() {
                    shift_position_delete(r, del_start, del_end);
                }
            }
            results.push((after, is_primary));
        }
        finish_multi_cursors(open, results, fallback);
        open.doc.merge_undo_since(undo_marker, before);
    }

    fn multi_delete_word_forward(&mut self) {
        let Some(open) = self.active_doc_mut() else { return };
        if !open.has_multi_cursor() {
            open.doc.delete_word_forward();
            return;
        }
        let fallback = open.doc.cursor();
        let before = open.doc.selection;
        let undo_marker = open.doc.undo_revision_marker();
        let ranges = collect_multi_ranges(open);
        let mut results: Vec<(Position, bool)> = Vec::with_capacity(ranges.len());
        for range in ranges.iter().rev().copied() {
            let MultiRange { start, end, is_primary } = range;
            let del_end = if start != end {
                end
            } else {
                open.doc.delete_word_forward_target(start)
            };
            open.doc.set_selection(start, end);
            open.doc.delete_word_forward();
            let after = open.doc.cursor();
            if start != del_end {
                for (r, _) in results.iter_mut() {
                    shift_position_delete(r, start, del_end);
                }
            }
            results.push((after, is_primary));
        }
        finish_multi_cursors(open, results, fallback);
        open.doc.merge_undo_since(undo_marker, before);
    }

    /// Indent or outdent the lines touched by every multi-cursor state as one
    /// atomic edit. For single-cursor documents this falls back to the
    /// existing line commands.
    fn multi_selection_states(open: &OpenDoc) -> Vec<Selection> {
        let mut states = Vec::with_capacity(
            1 + open.extra_selections.len() + open.extra_cursors.len(),
        );
        states.push(open.doc.selection);
        states.extend(open.extra_selections.iter().copied());
        states.extend(open.extra_cursors.iter().map(|&p| Selection::new(p)));
        states
    }

    fn store_multi_selection_states(open: &mut OpenDoc, states: Vec<Selection>) {
        let Some(&primary) = states.first() else {
            return;
        };
        open.doc.set_selection(primary.anchor, primary.cursor);
        open.extra_selections.clear();
        open.extra_cursors.clear();
        for state in states.into_iter().skip(1) {
            if state == primary {
                continue;
            }
            if state.is_empty() {
                if !open.extra_cursors.contains(&state.cursor) {
                    open.extra_cursors.push(state.cursor);
                }
            } else if !open.extra_selections.contains(&state) {
                open.extra_selections.push(state);
            }
        }
        if primary.is_empty() {
            open.extra_cursors.retain(|p| *p != primary.cursor);
        } else {
            open.extra_selections.retain(|s| *s != primary);
        }
        open.extra_selections.sort_by_key(|s| {
            let (start, end) = s.normalized();
            (start, end, s.anchor, s.cursor)
        });
        open.extra_cursors.sort();
    }

    pub(super) fn multi_shift_lines(&mut self, is_unshift: bool) -> bool {
        let Some(open) = self.active_doc_mut() else {
            return false;
        };
        if !open.has_multi_cursor() {
            return if is_unshift {
                open.doc.outdent_lines()
            } else {
                open.doc.indent_lines()
            };
        }
        let mut states = Self::multi_selection_states(open);
        let changed = open.doc.shift_lines_multi(
            &mut states,
            is_unshift,
            TAB_WIDTH,
            TAB_WIDTH,
            true,
            true,
        );
        if !changed {
            return false;
        }
        Self::store_multi_selection_states(open, states);
        true
    }

    /// Delete the lines touched by every multi-cursor state as one atomic
    /// edit, merging adjacent/overlapping ranges like VS Code's Delete Line.
    pub(super) fn multi_delete_lines(&mut self) -> bool {
        let Some(open) = self.active_doc_mut() else {
            return false;
        };
        let mut states = Self::multi_selection_states(open);
        if !open.doc.delete_lines_multi(&mut states) {
            return false;
        }
        Self::store_multi_selection_states(open, states);
        open.refresh_max_line_cols();
        true
    }

    /// Move every multi-cursor state's lines one line up or down as one
    /// atomic edit. Single-cursor documents use the established path.
    pub(super) fn multi_move_lines(&mut self, down: bool) -> bool {
        let Some(open) = self.active_doc_mut() else {
            return false;
        };
        if !open.has_multi_cursor() {
            let changed = open.doc.move_lines(down);
            if changed {
                open.refresh_max_line_cols();
            }
            return changed;
        }
        let mut states = Self::multi_selection_states(open);
        if !open.doc.move_lines_multi(&mut states, down) {
            return false;
        }
        Self::store_multi_selection_states(open, states);
        open.refresh_max_line_cols();
        true
    }

    /// Copy every multi-cursor state's lines up or down as one atomic edit.
    /// Single-cursor documents use the established path.
    pub(super) fn multi_copy_lines(&mut self, down: bool) -> bool {
        let Some(open) = self.active_doc_mut() else {
            return false;
        };
        if !open.has_multi_cursor() {
            let changed = open.doc.copy_lines(down);
            if changed {
                open.refresh_max_line_cols();
            }
            return changed;
        }
        let mut states = Self::multi_selection_states(open);
        if !open.doc.copy_lines_multi(&mut states, down) {
            return false;
        }
        Self::store_multi_selection_states(open, states);
        open.refresh_max_line_cols();
        true
    }

    /// Apply a line-comment operation to every cursor/selection as one atomic
    /// edit.
    pub(super) fn multi_line_comment(&mut self, mode: LineCommentMode) -> bool {
        let Some(open) = self.active_doc_mut() else {
            return false;
        };
        if !open.has_multi_cursor() {
            return match mode {
                LineCommentMode::Toggle => open.doc.toggle_line_comment(),
                LineCommentMode::Add => open.doc.add_line_comment(),
                LineCommentMode::Remove => open.doc.remove_line_comment(),
            };
        }
        let mut states = Self::multi_selection_states(open);
        if !open.doc.line_comment_multi(&mut states, mode) {
            return false;
        }
        Self::store_multi_selection_states(open, states);
        true
    }

    /// VS Code `expandLineSelection` (Ctrl+L): grow every selection one line
    /// downward from its starting line without modifying the buffer.
    pub(crate) fn expand_line_selection(&mut self) {
        let Some(open) = self.active_doc_mut() else {
            return;
        };
        if !open.has_multi_cursor() {
            open.doc.expand_line_selection();
        } else {
            let states = Self::multi_selection_states(open);
            let mapped: Vec<Selection> = states
                .iter()
                .map(|state| open.doc.expand_line_selection_state(*state))
                .collect();
            Self::store_multi_selection_states(open, mapped);
        }
        self.ensure_cursor_visible();
    }

    fn editor_key(&mut self, e: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.active.is_none() {
            return;
        }
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers.clone();
        let ctrl = mods.control;
        let shift = mods.shift;
        let alt = mods.alt;

        if ctrl {
            let lower = key.to_ascii_lowercase();
            match lower.as_str() {
                // Modifier-bound commands (undo, copy, find, ...) go through
                // the keymap; these are motions that take selection extension.
                "left" => self.editor_motion(Motion::WordLeft, shift),
                "right" => self.editor_motion(Motion::WordRight, shift),
                "home" => self.editor_motion(Motion::DocStart, shift),
                "end" => self.editor_motion(Motion::DocEnd, shift),
                "backspace" => {
                    self.multi_delete_word_backward();
                    self.ensure_cursor_visible();
                    self.lsp_after_editor_edit(None, cx);
                }
                "delete" => {
                    self.multi_delete_word_forward();
                    self.ensure_cursor_visible();
                    self.lsp_after_editor_edit(None, cx);
                }
                _ => return,
            }
            cx.notify();
            return;
        }
        if alt {
            match key {
                "Up" => {
                    // Alt+Up/Down: scroll without moving the cursor
                    self.scroll_editor(1.0, 0.0);
                    cx.notify();
                }
                "Down" => {
                    self.scroll_editor(-1.0, 0.0);
                    cx.notify();
                }
                "]" | "bracketright" => {
                    if self.cycle_inline_completion(1) {
                        cx.notify();
                    }
                }
                "[" | "bracketleft" => {
                    if self.cycle_inline_completion(-1) {
                        cx.notify();
                    }
                }
                _ => {}
            }
            return;
        }

        if (key == "Tab" || key == "ISO_Left_Tab" || key == "BackTab") && !ctrl && !alt {
            let forward = key == "Tab" && !shift;
            if let Some(open) = self.active_doc_mut() {
                if open.doc.snippet_active() {
                    open.doc.snippet_tab(forward);
                    self.ensure_cursor_visible();
                    cx.notify();
                    return;
                }
            }
        }

        match key {
            "Left" => self.editor_motion(Motion::Left, shift),
            "Right" => self.editor_motion(Motion::Right, shift),
            "Up" => self.editor_motion(Motion::Up, shift),
            "Down" => self.editor_motion(Motion::Down, shift),
            "Home" => self.editor_motion(Motion::Home, shift),
            "End" => self.editor_motion(Motion::End, shift),
            "Prior" | "Page_Up" => {
                let n = self.page_lines();
                self.editor_motion(Motion::PageUp(n), shift);
            }
            "Next" | "Page_Down" => {
                let n = self.page_lines();
                self.editor_motion(Motion::PageDown(n), shift);
            }
            "Return" | "KP_Enter" => {
                self.signature_help = None;
                self.signature_help_pending = false;
                if self
                    .active_doc()
                    .map(|o| o.has_multi_cursor())
                    .unwrap_or(false)
                {
                    self.multi_insert_text("\n");
                } else if let Some(open) = self.active_doc_mut() {
                    open.doc.insert_newline();
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "BackSpace" => {
                self.multi_delete_backward();
                self.signature_help = None;
                self.signature_help_pending = false;
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "Delete" => {
                self.multi_delete_forward();
                self.signature_help = None;
                self.signature_help_pending = false;
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "Tab" => {
                self.signature_help = None;
                self.signature_help_pending = false;
                if self
                    .active_doc()
                    .is_some_and(|open| open.has_multi_cursor())
                {
                    if shift {
                        self.multi_shift_lines(true);
                    } else {
                        let point_only = self.active_doc().is_some_and(|open| {
                            open.doc.selection.is_empty()
                                && open.extra_selections.is_empty()
                        });
                        if point_only {
                            self.multi_insert_text(crate::model::document::INDENT);
                        } else {
                            self.multi_shift_lines(false);
                        }
                    }
                } else if let Some(open) = self.active_doc_mut() {
                    if shift {
                        open.doc.outdent();
                    } else {
                        open.doc.indent();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "ISO_Left_Tab" | "BackTab" => {
                self.signature_help = None;
                self.signature_help_pending = false;
                if self
                    .active_doc()
                    .is_some_and(|open| open.has_multi_cursor())
                {
                    self.multi_shift_lines(true);
                } else if let Some(open) = self.active_doc_mut() {
                    open.doc.outdent();
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "Escape" => {
                if let Some(open) = self.active_doc_mut() {
                    let cursor = open.doc.cursor();
                    open.doc.cancel_snippet();
                    open.doc.set_cursor(cursor, false);
                    open.clear_multi_cursors();
                }
                self.lsp_after_editor_edit(None, cx);
            }
            "space" => {
                self.signature_help = None;
                self.signature_help_pending = false;
                self.multi_insert_text(" ");
                self.lsp_trigger_on_type_formatting(' ');
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(Some(' '), cx);
            }
            _ => {
                let mut typed: Option<String> = None;
                let mut typed_char: Option<char> = None;
                if let Some(ch) = e.keystroke.key_char.as_deref() {
                    if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                        let mut chars = ch.chars();
                        let single = match (chars.next(), chars.next()) {
                            (Some(c), None) => Some(c),
                            _ => None,
                        };
                        let ch = ch.to_string();
                        self.signature_help = None;
                        self.signature_help_pending = false;
                        self.multi_insert_text(&ch);
                        if let Some(c) = single {
                            self.lsp_trigger_on_type_formatting(c);
                        }
                        self.ensure_cursor_visible();
                        typed = Some(ch);
                        typed_char = single;
                    }
                }
                if let Some(ch) = typed {
                    if ch == ")" {
                        self.signature_help = None;
                        self.signature_help_pending = false;
                    } else {
                        self.maybe_trigger_signature_help(&ch, cx);
                    }
                    self.lsp_after_editor_edit(typed_char, cx);
                }
            }
        }
        cx.notify();
    }

    fn explorer_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers;
        let rows = self.workspace.rows();
        if rows.is_empty() {
            return;
        }
        let cur = self
            .workspace
            .selected
            .as_ref()
            .and_then(|p| rows.iter().position(|r| &r.path == p));
        match key {
            "Up" => {
                let idx = match cur {
                    Some(i) => i.saturating_sub(1),
                    None => 0,
                };
                if mods.shift {
                    self.extend_explorer_selection(&rows[idx].path);
                } else {
                    self.select_explorer_single(&rows[idx].path);
                }
            }
            "Down" => {
                let idx = match cur {
                    Some(i) => (i + 1).min(rows.len() - 1),
                    None => 0,
                };
                if mods.shift {
                    self.extend_explorer_selection(&rows[idx].path);
                } else {
                    self.select_explorer_single(&rows[idx].path);
                }
            }
            "Right" => {
                if let Some(i) = cur {
                    if rows[i].is_dir && !rows[i].expanded {
                        let p = rows[i].path.clone();
                        self.workspace.toggle_dir(&p);
                    }
                }
            }
            "Left" => {
                if let Some(i) = cur {
                    if rows[i].is_dir && rows[i].expanded {
                        let p = rows[i].path.clone();
                        self.workspace.toggle_dir(&p);
                        self.prune_explorer_selection_to_visible();
                    } else if let Some(parent) = rows[i].path.parent() {
                        self.select_explorer_single(parent);
                    }
                }
            }
            "Return" | "KP_Enter" => {
                if let Some(i) = cur {
                    let row = rows[i].clone();
                    if row.is_dir {
                        self.workspace.toggle_dir(&row.path);
                    } else {
                        self.load_file(&row.path);
                        let _ = window;
                    }
                }
            }
            "Delete" => {
                self.prompt_explorer_delete();
            }
            _ => {}
        }
        cx.notify();
    }

    fn search_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers;
        let mut changed = false;
        match key {
            "Escape" => {
                if self.sidebar == SidebarView::Search {
                    self.focus = FocusArea::Editor;
                }
            }
            "Tab" | "ISO_Left_Tab" | "BackTab" => {
                let fields: &[super::SearchField] = if self.search_replace_open {
                    &[
                        super::SearchField::Query,
                        super::SearchField::Replace,
                        super::SearchField::Include,
                        super::SearchField::Exclude,
                    ]
                } else {
                    &[
                        super::SearchField::Query,
                        super::SearchField::Include,
                        super::SearchField::Exclude,
                    ]
                };
                let backwards = key != "Tab" || mods.shift;
                let idx = fields
                    .iter()
                    .position(|field| *field == self.search_field)
                    .unwrap_or(0);
                let next = if backwards {
                    (idx + fields.len() - 1) % fields.len()
                } else {
                    (idx + 1) % fields.len()
                };
                self.search_field = fields[next];
                cx.notify();
                return;
            }
            "Return" | "KP_Enter" => {
                if mods.control && mods.alt {
                    self.run_replace_all(cx);
                } else {
                    self.run_search(cx);
                }
                let _ = window;
            }
            "BackSpace" => {
                let buffer = self.search_field_mut();
                if mods.control || mods.alt {
                    super::delete_word_backward(buffer);
                } else {
                    buffer.pop();
                }
                changed = true;
            }
            "Delete" if mods.control => {
                super::delete_word_forward(self.search_field_mut());
                changed = true;
            }
            "space" => {
                if !mods.control && !mods.alt {
                    self.search_field_mut().push(' ');
                    changed = true;
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            self.search_field_mut().push_str(ch);
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed && self.search_field != super::SearchField::Replace {
            if self.search_query.trim().is_empty() {
                self.invalidate_search();
            } else {
                self.run_search(cx);
            }
        }
        cx.notify();
    }

    fn search_field_mut(&mut self) -> &mut String {
        match self.search_field {
            super::SearchField::Query => &mut self.search_query,
            super::SearchField::Replace => &mut self.search_replace,
            super::SearchField::Include => &mut self.search_include,
            super::SearchField::Exclude => &mut self.search_exclude,
        }
    }

    // ---- find -------------------------------------------------------------

    pub(crate) fn open_find(&mut self) {
        self.open_find_with(false);
    }

    pub(crate) fn open_find_replace(&mut self) {
        self.open_find_with(true);
    }

    fn open_find_with(&mut self, replace: bool) {
        self.find.open = true;
        self.find.focus_replace = false;
        if replace {
            self.find.replace_open = true;
        }
        self.focus = FocusArea::Find;
        if let Some(open) = self.active_doc() {
            if let Some((a, b)) = open.doc.selected_range() {
                if a.line == b.line {
                    let text = open.doc.slice(a, b);
                    if !text.is_empty() && !text.contains('\n') {
                        self.find.query = text;
                        self.find.index = 0;
                    }
                }
            }
        }
        self.jump_to_find(0);
    }

    fn find_matches_for(&mut self, idx: usize) -> Rc<Vec<FindMatch>> {
        let query = self.find.query.clone();
        let case = self.find.case_sensitive;
        let whole_word = self.find.whole_word;
        let regex = self.find.regex;
        let selection = if self.find.in_selection {
            self.find.selection_range
        } else {
            None
        };
        if query.is_empty() {
            return Rc::new(Vec::new());
        }
        let Some(open) = self.docs.get_mut(idx) else {
            return Rc::new(Vec::new());
        };
        let version = open.doc.version;
        if let Some(cache) = &open.find_cache {
            if cache.version == version
                && cache.case_sensitive == case
                && cache.whole_word == whole_word
                && cache.regex == regex
                && cache.selection == selection
                && cache.query == query
            {
                return cache.matches.clone();
            }
        }
        let options = crate::model::document::FindOptions {
            case_sensitive: case,
            whole_word,
            regex,
            selection,
        };
        let matches = Rc::new(open.doc.find_all_with_options(&query, options, 2000));
        open.find_cache = Some(FindCache {
            version,
            query,
            case_sensitive: case,
            whole_word,
            regex,
            selection,
            matches: matches.clone(),
        });
        matches
    }

    fn toggle_find_in_selection(&mut self) {
        self.with_cursor_history(|this| {
            if this.find.in_selection {
                this.find.in_selection = false;
                this.find.selection_range = None;
            } else {
                let Some((start, end)) = this.active_doc().and_then(|o| o.doc.selected_range())
                else {
                    this.status_message = Some("No selection to search in".to_string());
                    return;
                };
                this.find.in_selection = true;
                this.find.selection_range = Some((start, end));
            }
            this.find.index = 0;
            this.jump_to_find(0);
        });
    }

    fn toggle_find_preserve_case(&mut self) {
        self.find.preserve_case = !self.find.preserve_case;
    }

    fn toggle_find_case(&mut self) {
        self.with_cursor_history(|this| {
            this.find.case_sensitive = !this.find.case_sensitive;
            this.find.index = 0;
            this.jump_to_find(0);
        });
    }

    fn toggle_find_whole_word(&mut self) {
        self.with_cursor_history(|this| {
            this.find.whole_word = !this.find.whole_word;
            this.find.index = 0;
            this.jump_to_find(0);
        });
    }

    fn toggle_find_regex(&mut self) {
        self.with_cursor_history(|this| {
            this.find.regex = !this.find.regex;
            this.find.index = 0;
            this.jump_to_find(0);
        });
    }

    /// F3 / Shift+F3. Opens the find widget and seeds it from a single-line
    /// selection when the query is empty, otherwise steps from the current
    /// match relative to the active selection.
    pub(crate) fn find_next_previous(&mut self, delta: isize) {
        if self.active_doc().is_none() {
            return;
        }
        if self.find.open && !self.find.query.is_empty() {
            self.find_step(delta);
            self.ensure_cursor_visible();
            return;
        }
        self.find.open = true;
        self.find.focus_replace = false;
        self.focus = FocusArea::Find;
        if self.find.query.is_empty() {
            if let Some(open) = self.active_doc() {
                if let Some((a, b)) = open.doc.selected_range() {
                    if a.line == b.line {
                        let text = open.doc.slice(a, b);
                        if !text.is_empty() && !text.contains('\n') {
                            self.find.query = text;
                            self.find.index = 0;
                        }
                    }
                }
            }
        }
        if self.find.query.is_empty() {
            return;
        }
        let matches = self.find_matches();
        if matches.is_empty() {
            self.find.index = 0;
            return;
        }
        let Some(open) = self.active_doc() else {
            return;
        };
        let (start, end) = open.doc.selection.normalized();
        let next = if let Some(idx) = matches
            .iter()
            .position(|m| m.start == start && m.end == end)
        {
            (idx as isize + delta).rem_euclid(matches.len() as isize) as usize
        } else if delta >= 0 {
            matches
                .iter()
                .position(|m| m.start >= end)
                .unwrap_or(0)
        } else {
            matches
                .iter()
                .rposition(|m| m.end <= start)
                .unwrap_or(matches.len() - 1)
        };
        self.jump_to_find(next);
        self.ensure_cursor_visible();
    }

    fn find_matches(&mut self) -> Rc<Vec<FindMatch>> {
        match self.active {
            Some(idx) if idx < self.docs.len() => self.find_matches_for(idx),
            _ => Rc::new(Vec::new()),
        }
    }

    fn jump_to_find(&mut self, index: usize) {
        let matches = self.find_matches();
        if matches.is_empty() {
            self.find.index = 0;
            return;
        }
        let idx = index % matches.len();
        self.find.index = idx;
        let m = matches[idx].clone();
        if let Some(open) = self.active_doc_mut() {
            open.doc.set_selection(m.start, m.end);
        }
        self.ensure_cursor_visible();
    }

    fn find_step(&mut self, delta: isize) {
        let matches = self.find_matches();
        if matches.is_empty() {
            self.find.index = 0;
            return;
        }
        let cur = self.find.index.min(matches.len() - 1) as isize;
        let next = (cur + delta).rem_euclid(matches.len() as isize) as usize;
        self.jump_to_find(next);
    }

    /// Replace the current match with the replacement text and advance.
    pub(crate) fn replace_current(&mut self) {
        let matches = self.find_matches();
        if matches.is_empty() {
            self.find.index = 0;
            return;
        }
        let idx = self.find.index.min(matches.len() - 1);
        let m = matches[idx].clone();
        let base = crate::model::document::normalize_newlines(&self.find.replace);
        let replacement = if self.find.preserve_case {
            let matched = self
                .active_doc()
                .map(|open| open.doc.slice(m.start, m.end))
                .unwrap_or_default();
            crate::model::document::preserve_case_replace(&matched, &base)
        } else {
            base
        };
        let old_sel_end = if self.find.in_selection {
            self.find
                .selection_range
                .and_then(|(_, end)| self.active_doc().map(|open| open.doc.offset_of(end)))
        } else {
            None
        };
        let mut delta: isize = replacement.chars().count() as isize;
        if let Some(open) = self.active_doc() {
            let removed = open
                .doc
                .offset_of(m.end)
                .saturating_sub(open.doc.offset_of(m.start));
            delta -= removed as isize;
        }
        if let Some(open) = self.active_doc_mut() {
            open.doc.apply_edit(m.start, m.end, &replacement);
            open.refresh_max_line_cols();
        }
        if let (Some((start, _)), Some(old_end)) = (self.find.selection_range, old_sel_end) {
            let new_end = if delta >= 0 {
                old_end.saturating_add(delta as usize)
            } else {
                old_end.saturating_sub((-delta) as usize)
            };
            if let Some(pos) = self
                .active_doc()
                .map(|open| open.doc.position_of_offset(new_end))
            {
                self.find.selection_range = Some((start, pos));
            }
        }
        let after = self.find_matches();
        if after.is_empty() {
            self.find.index = 0;
            if let Some(open) = self.active_doc_mut() {
                open.doc.set_cursor(m.start, false);
            }
        } else {
            let next = idx.min(after.len() - 1);
            self.jump_to_find(next);
        }
        self.status_message = Some("Replaced 1 occurrence".to_string());
        self.ensure_cursor_visible();
    }

    /// Replace every match as a single undoable edit.
    pub(crate) fn replace_all(&mut self) {
        let matches = self.find_matches();
        if matches.is_empty() {
            self.status_message = Some("No results to replace".to_string());
            return;
        }
        let base = crate::model::document::normalize_newlines(&self.find.replace);
        let preserve_case = self.find.preserve_case;
        let old_sel_end = if self.find.in_selection {
            self.find
                .selection_range
                .and_then(|(_, end)| self.active_doc().map(|open| open.doc.offset_of(end)))
        } else {
            None
        };
        let mut total_delta: isize = 0;
        let mut replacements: Vec<String> = Vec::with_capacity(matches.len());
        {
            let open = self.active_doc();
            for m in matches.iter() {
                let replacement = if preserve_case {
                    let matched = open
                        .map(|o| o.doc.slice(m.start, m.end))
                        .unwrap_or_default();
                    crate::model::document::preserve_case_replace(&matched, &base)
                } else {
                    base.clone()
                };
                if let Some(o) = open {
                    let removed = o
                        .doc
                        .offset_of(m.end)
                        .saturating_sub(o.doc.offset_of(m.start));
                    total_delta += replacement.chars().count() as isize - removed as isize;
                }
                replacements.push(replacement);
            }
        }
        let count = matches.len();
        let selection_after = Selection::new(TextDocument::end_of_text(
            matches[0].start,
            &replacements[0],
        ));
        let edits: Vec<(Position, Position, &str)> = matches
            .iter()
            .zip(replacements.iter())
            .map(|(m, replacement)| (m.start, m.end, replacement.as_str()))
            .collect();
        if let Some(open) = self.active_doc_mut() {
            open.doc.apply_edits_atomic(&edits, selection_after);
            open.refresh_max_line_cols();
        }
        if let (Some((start, _)), Some(old_end)) = (self.find.selection_range, old_sel_end) {
            let new_end = if total_delta >= 0 {
                old_end.saturating_add(total_delta as usize)
            } else {
                old_end.saturating_sub((-total_delta) as usize)
            };
            if let Some(pos) = self
                .active_doc()
                .map(|open| open.doc.position_of_offset(new_end))
            {
                self.find.selection_range = Some((start, pos));
            }
        }
        let after = self.find_matches();
        if after.is_empty() {
            self.find.index = 0;
        } else {
            self.jump_to_find(0);
        }
        self.status_message = Some(format!(
            "Replaced {count} occurrence{}",
            if count == 1 { "" } else { "s" }
        ));
        self.ensure_cursor_visible();
    }

    fn find_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        if mods.alt && !mods.control {
            match key.to_ascii_lowercase().as_str() {
                "c" => self.toggle_find_case(),
                "w" => self.toggle_find_whole_word(),
                "r" => self.toggle_find_regex(),
                "l" => self.toggle_find_in_selection(),
                "p" => self.toggle_find_preserve_case(),
                _ => {}
            }
            cx.notify();
            return;
        }
        match key {
            "Escape" => {
                self.find.open = false;
                self.find.focus_replace = false;
                self.focus = FocusArea::Editor;
            }
            "Tab" | "ISO_Left_Tab" | "BackTab" => {
                if self.find.replace_open {
                    self.find.focus_replace = !self.find.focus_replace;
                }
            }
            "Return" | "KP_Enter" => {
                if self.find.focus_replace {
                    self.replace_current();
                } else if mods.shift {
                    self.find_step(-1);
                } else {
                    self.find_step(1);
                }
            }
            "BackSpace" => {
                if self.find.focus_replace {
                    if mods.control || mods.alt {
                        super::delete_word_backward(&mut self.find.replace);
                    } else {
                        self.find.replace.pop();
                    }
                } else {
                    if mods.control || mods.alt {
                        super::delete_word_backward(&mut self.find.query);
                    } else {
                        self.find.query.pop();
                    }
                    self.find.index = 0;
                    self.jump_to_find(0);
                }
            }
            "space" if !mods.control && !mods.alt => {
                if self.find.focus_replace {
                    self.find.replace.push(' ');
                } else {
                    self.find.query.push(' ');
                    self.find.index = 0;
                    self.jump_to_find(0);
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            if self.find.focus_replace {
                                self.find.replace.push_str(ch);
                            } else {
                                self.find.query.push_str(ch);
                                self.find.index = 0;
                                self.jump_to_find(0);
                            }
                        }
                    }
                }
            }
        }
        let _ = window;
        cx.notify();
    }

    // ---- tabs / breadcrumbs -----------------------------------------------

    pub(crate) fn render_editor_col(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let active_tab = if self.settings_open
            || self.keybindings_open
            || self.diff_editor.is_some()
            || self.merge_editor.is_some()
            || self.active_webview.is_some()
        {
            None
        } else if let Some(split) = self.split.as_ref() {
            self.active
                .filter(|&idx| idx < self.docs.len())
                .map(|idx| (split.active_group, idx))
        } else {
            self.active
                .filter(|&idx| idx < self.docs.len())
                .map(|idx| (0, idx))
        };
        if let Some(key) = active_tab {
            if self.last_active_tab != Some(key) {
                self.last_active_tab = Some(key);
                self.tab_scroll_pending = Some(key);
                self.tab_scroll_retry = 0;
            }
        } else {
            self.last_active_tab = None;
        }
        if self.split.is_some()
            && !self.settings_open
            && !self.keybindings_open
            && self.diff_editor.is_none()
            && self.merge_editor.is_none()
            && self.active_webview.is_none()
        {
            let mut col = div().class("editor-col");
            col = col.child(self.render_editor_groups(window, cx));
            if self.panel_shown() {
                col = col.child(self.render_panel_resizer(cx));
                col = col.child(self.render_panel(window, cx));
            }
            return col;
        }
        let mut col = div().class("editor-col");
        if self.tabs_visible() {
            col = col.child(self.render_tabs(window, cx));
        }
        if self.settings_open {
            col = col.child(self.render_settings_view(cx));
            if self.panel_shown() {
                col = col.child(self.render_panel_resizer(cx));
                col = col.child(self.render_panel(window, cx));
            }
            return col;
        }
        if self.keybindings_open {
            col = col.child(self.render_keybindings_view(cx));
            if self.panel_shown() {
                col = col.child(self.render_panel_resizer(cx));
                col = col.child(self.render_panel(window, cx));
            }
            return col;
        }
        if self.diff_editor.is_some() {
            col = col.child(self.render_diff_editor(cx));
            if self.panel_shown() {
                col = col.child(self.render_panel_resizer(cx));
                col = col.child(self.render_panel(window, cx));
            }
            return col;
        }
        if self.merge_editor.is_some() {
            col = col.child(self.render_merge_editor(cx));
            if self.panel_shown() {
                col = col.child(self.render_panel_resizer(cx));
                col = col.child(self.render_panel(window, cx));
            }
            return col;
        }
        if let Some(panel_id) = self.active_webview.clone() {
            if self.ext_webviews.contains_key(&panel_id) {
                col = col.child(self.render_webview_panel(&panel_id, cx));
                if self.panel_shown() {
                    col = col.child(self.render_panel_resizer(cx));
                    col = col.child(self.render_panel(window, cx));
                }
                return col;
            }
            self.active_webview = None;
        }
        if self.breadcrumbs_visible() {
            col = col.child(self.render_breadcrumbs(cx));
        }
        if self.active.is_some() {
            col = col.child(self.render_viewport(cx));
        } else {
            col = col.child(self.render_welcome(cx));
        }
        if self.panel_shown() {
            col = col.child(self.render_panel_resizer(cx));
            col = col.child(self.render_panel(window, cx));
        }
        col
    }

    fn render_editor_groups(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        // Move the layout out for the frame instead of cloning every group,
        // tab list, and weight vector. No synchronous render path reads
        // `self.split`; event listeners only read it after it is restored.
        let Some(split) = self.split.take() else {
            return div().class("editor-groups");
        };
        let mut horizontal_resizers = 0usize;
        let mut vertical_resizers = 0usize;
        let root = self.render_editor_layout_node(
            &split.layout,
            &split,
            window,
            &mut horizontal_resizers,
            &mut vertical_resizers,
            cx,
        );
        self.split = Some(split);
        root
    }

    fn render_editor_layout_node(
        &mut self,
        node: &EditorLayout,
        split: &EditorSplit,
        window: &mut Window,
        horizontal_resizers: &mut usize,
        vertical_resizers: &mut usize,
        cx: &mut Context<Self>,
    ) -> Div {
        match node {
            EditorLayout::Leaf(group) => {
                let group = *group;
                let focused = split.active_group == group;
                let active_idx = if focused {
                    self.active
                } else {
                    split
                        .groups
                        .get(group)
                        .and_then(|g| g.active.or_else(|| g.tabs.first().copied()))
                };
                let tabs = split
                    .groups
                    .get(group)
                    .map(|g| g.tabs.as_slice())
                    .unwrap_or(&[]);
                let (left_peer, top_peer) = split.layout.group_edges(group);
                self.render_editor_group(
                    group,
                    active_idx,
                    focused,
                    left_peer,
                    top_peer,
                    tabs,
                    window,
                    cx,
                )
                .style(css!("min-width: 0; min-height: 0;"))
            }
            EditorLayout::Split {
                id,
                orientation,
                children,
                weights,
            } => {
                let horizontal = *orientation == SplitOrientation::Horizontal;
                let mut container = div()
                    .id(format!("editor-split-{id}"))
                    .class(if horizontal {
                        "editor-split horizontal"
                    } else {
                        "editor-split vertical"
                    });
                let count = children.len();
                for (index, child) in children.iter().enumerate() {
                    let weight = weights
                        .get(index)
                        .copied()
                        .unwrap_or(1.0 / count.max(1) as f32)
                        .max(0.0001);
                    let child_el = self
                        .render_editor_layout_node(
                            child,
                            split,
                            window,
                            horizontal_resizers,
                            vertical_resizers,
                            cx,
                        )
                        .decl(Decl::one(Prop::named("flex"), Tok::Num(weight)))
                        .style(css!("min-width: 0; min-height: 0;"));
                    container = container.child(child_el);
                    if index + 1 < count {
                        container = container.child(self.render_editor_split_resizer_at(
                            *id,
                            *orientation,
                            index,
                            horizontal_resizers,
                            vertical_resizers,
                            cx,
                        ));
                    }
                }
                container
            }
        }
    }

    fn render_editor_split_resizer_at(
        &mut self,
        node_id: usize,
        orientation: SplitOrientation,
        boundary: usize,
        horizontal_resizers: &mut usize,
        vertical_resizers: &mut usize,
        cx: &mut Context<Self>,
    ) -> Div {
        let dragging = matches!(
            self.resize_drag,
            Some(super::ResizeDrag::EditorSplit {
                node_id: active_node,
                boundary: active_boundary,
            }) if active_node == node_id && active_boundary == boundary
        );
        let horizontal = orientation == SplitOrientation::Horizontal;
        let (id, class) = if horizontal {
            let index = *horizontal_resizers;
            *horizontal_resizers += 1;
            let id = if index == 0 {
                "editor-split-resizer".to_string()
            } else {
                format!("editor-split-resizer-{index}")
            };
            let class = if dragging {
                "resizer resizer-v editor-split-resizer horizontal dragging"
            } else {
                "resizer resizer-v editor-split-resizer horizontal"
            };
            (id, class)
        } else {
            let index = *vertical_resizers;
            *vertical_resizers += 1;
            let id = if index == 0 {
                "editor-split-resizer-v".to_string()
            } else {
                format!("editor-split-resizer-v-{index}")
            };
            let class = if dragging {
                "resizer resizer-h editor-split-resizer vertical dragging"
            } else {
                "resizer resizer-h editor-split-resizer vertical"
            };
            (id, class)
        };
        div()
            .id(id)
            .class(class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.resize_drag = Some(super::ResizeDrag::EditorSplit {
                        node_id,
                        boundary,
                    });
                    cx.notify();
                }),
            )
            .on_double_click(cx.listener(move |this, _, _, cx| {
                if let Some(split) = this.split.as_mut() {
                    if split.layout.equalize(node_id, boundary) {
                        split.sync_geometry();
                        this.schedule_session_save();
                    }
                }
                cx.notify();
            }))
    }

    fn render_editor_group(
        &mut self,
        group: usize,
        idx: Option<usize>,
        focused: bool,
        left_peer: bool,
        top_peer: bool,
        tabs: &[usize],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut class = String::from("editor-group");
        if focused {
            class.push_str(" focused");
        }
        if left_peer {
            class.push_str(" split-right");
        }
        if top_peer {
            class.push_str(" split-below");
        }
        let mut pane = div()
            .id(format!("editor-group-{group}"))
            .class(class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.focus_editor_group(group);
                    cx.notify();
                }),
            );
        if self.tabs_visible() {
            pane = pane.child(self.render_group_tabs(group, tabs, idx, window, cx));
        }
        if self.breadcrumbs_visible_for(idx) {
            pane = pane.child(self.render_breadcrumbs_for(idx, group, cx));
        }
        if let Some(i) = idx {
            pane = pane.child(self.render_viewport_idx(i, group, focused, cx));
        } else {
            pane = pane.child(self.render_welcome(cx));
        }
        pane
    }

    /// Reveal the active tab horizontally inside its group's scroll strip.
    /// Uses the previous frame's bounds, so a newly added tab retries once
    /// after it has been laid out.
    fn reveal_pending_tab(
        &mut self,
        window: &mut Window,
        group: usize,
        split: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((pending_group, doc)) = self.tab_scroll_pending else {
            return;
        };
        if pending_group != group {
            return;
        }
        let bar_id = format!("tabs-scroll-{group}");
        let tab_id = if split {
            format!("tab-{group}-{doc}")
        } else {
            format!("tab-{doc}")
        };
        let (Some(bar), Some(tab)) = (window.bounds_of(&bar_id), window.bounds_of(&tab_id))
        else {
            if self.tab_scroll_retry < 2 {
                self.tab_scroll_retry += 1;
                cx.notify();
            } else {
                self.tab_scroll_pending = None;
                self.tab_scroll_retry = 0;
            }
            return;
        };
        let (current, _) = window.scroll_offset(&bar_id);
        let bar_left = bar.origin.x;
        let bar_right = bar_left + bar.size.width;
        let tab_left = tab.origin.x;
        let tab_right = tab_left + tab.size.width;
        let target = if tab_left < bar_left {
            current + (tab_left - bar_left)
        } else if tab_right > bar_right {
            current + (tab_right - bar_right)
        } else {
            current
        }
        .max(0.0);
        if (target - current).abs() > 0.5 {
            window.set_scroll_offset(&bar_id, target, 0.0);
        }
        self.tab_scroll_pending = None;
        self.tab_scroll_retry = 0;
    }

    fn render_group_tabs(
        &mut self,
        group: usize,
        tabs: &[usize],
        active_idx: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        self.reveal_pending_tab(window, group, true, cx);
        let drop_index = self.tab_drag.as_ref().and_then(|drag| {
            (drag.active && drag.drop_group == Some(group))
                .then_some(drag.drop_index)
                .flatten()
        });
        let bar_class = if drop_index.is_some() {
            "tabs-bar drop-target"
        } else {
            "tabs-bar"
        };
        let mut scroll = div()
            .id(format!("tabs-scroll-{group}"))
            .class("tabs-scroll");
        let mut visual = 0usize;
        for &i in tabs {
            if i >= self.docs.len() {
                continue;
            }
            if drop_index == Some(visual) {
                scroll = scroll.child(div().class("tab-drop-marker"));
            }
            let active = active_idx == Some(i);
            let name = self.doc_display_name(i);
            let dirty = self.docs[i].doc.dirty;
            let lang = self.docs[i].doc.language;
            let icon = self.file_icon_for(lang, self.docs[i].doc.path.as_deref(), &name);
            let class = if active { "tab active" } else { "tab" };
            let mut tab = div()
                .id(format!("tab-{group}-{i}"))
                .class(class)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.focus_editor_group(group);
                        this.activate_doc(i);
                        this.begin_tab_drag(group, i, e.position.x.0, e.position.y.0);
                        cx.notify();
                    }),
                )
                .on_context_menu(cx.listener(
                    move |this, e: &ContextMenuEvent, _, cx| {
                        cx.stop_propagation();
                        this.focus_editor_group(group);
                        this.activate_doc(i);
                        this.context_menu = Some(super::ContextMenuState {
                            x: e.position.x.0,
                            y: e.position.y.0,
                            target: super::ContextMenuTarget::EditorTab { group, doc: i },
                            submenus: Vec::new(),
                        });
                        cx.notify();
                    },
                ))
                .child(div().class("tab-top"))
                .child(icon)
                .child(span().class("tab-name").child(name));
            if dirty {
                tab = tab.child(div().class("tab-dirty").child(div().class("tab-dirty-dot")));
            }
            tab = tab.child(
                div()
                    .id(format!("tab-close-{group}-{i}"))
                    .class("tab-close")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.request_close_tab_in_group(i, group);
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::CLOSE)),
            );
            scroll = scroll.child(tab);
            visual += 1;
        }
        if drop_index == Some(visual) {
            scroll = scroll.child(div().class("tab-drop-marker"));
        }
        div()
            .id(format!("tabs-bar-{group}"))
            .class(bar_class)
            .child(scroll)
            .child(self.render_tab_actions(group, active_idx, cx))
    }

    fn render_tab_actions(
        &mut self,
        group: usize,
        doc_idx: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Div {
        let split_btn = div()
            .id(format!("tab-split-{group}"))
            .class("tabs-action")
            .title("Split Editor Right")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if this.split.is_none() {
                        this.focus_editor_group(group);
                    }
                    this.split_editor_group();
                    cx.notify();
                }),
            )
            .child(icons::icon(icons::SPLIT_HORIZONTAL));
        let more_btn = div()
            .id(format!("tab-more-{group}"))
            .class("tabs-action more")
            .title("More Actions...")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let pos = window
                        .bounds_of(&format!("tab-more-{group}"))
                        .map(|b| (b.origin.x, b.origin.y + b.size.height))
                        .unwrap_or((e.position.x.0, e.position.y.0));
                    this.editor_tab_menu_submenus.clear();
                    this.editor_tab_menu = Some((group, pos.0, pos.1));
                    cx.notify();
                }),
            )
            .child(icons::icon(icons::ELLIPSIS));
        let actions = div().class("tabs-actions");
        let actions =
            self.append_editor_title_inline_actions(actions, group, doc_idx, cx);
        actions.child(split_btn).child(more_btn)
    }

    pub(crate) fn render_editor_tab_menu_layer(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let (group, x, y) = self.editor_tab_menu?;
        let entries: [(&str, &str, &str, &str); 6] = [
            ("editor-tab-menu-split", "Split Editor Right", "Ctrl+\\", "view.split_editor"),
            (
                "editor-tab-menu-split-down",
                "Split Editor Down",
                "Ctrl+K Ctrl+\\",
                "view.split_editor_down",
            ),
            (
                "editor-tab-menu-close-group",
                "Close Editor Group",
                "Ctrl+K W",
                "view.close_editor_group",
            ),
            ("editor-tab-menu-save", "Save", "Ctrl+S", "file.save"),
            ("editor-tab-menu-close-all", "Close All", "", "file.close_all"),
            ("editor-tab-menu-settings", "Open Settings", "Ctrl+,", "preferences.open_settings"),
        ];
        let scrim = div().class("menu-scrim").on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.editor_tab_menu = None;
                this.editor_tab_menu_submenus.clear();
                cx.notify();
            }),
        );
        let mut dropdown = div()
            .id("editor-tab-menu")
            .class("menu-dropdown editor-tab-menu")
            .left(px(x.max(8.0)))
            .top(px(y.max(8.0)));
        for (id, label, key, cmd) in entries {
            let mut row = div()
                .id(id)
                .class("menu-row")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.editor_tab_menu = None;
                    this.editor_tab_menu_submenus.clear();
                    // Menu actions are scoped to the group whose "More"
                    // button opened the menu, even if another group had focus.
                    if this.split.is_some() {
                        this.focus_editor_group(group);
                    }
                    this.execute_command(cmd, window, cx);
                }))
                .child(span().child(label.to_string()));
            if !key.is_empty() {
                row = row.child(span().class("mkey").child(key.to_string()));
            }
            dropdown = dropdown.child(row);
        }
        let extension_rows = self.render_editor_title_overflow_extensions(group, cx);
        if !extension_rows.is_empty() {
            dropdown = dropdown.child(div().class("menu-sep"));
            for row in extension_rows {
                dropdown = dropdown.child(row);
            }
        }
        Some(div().child(scrim).child(dropdown))
    }

    fn render_panel_resizer(&mut self, cx: &mut Context<Self>) -> Div {
        let dragging = self.resize_drag == Some(super::ResizeDrag::Panel);
        let class = if dragging {
            "resizer resizer-h dragging"
        } else {
            "resizer resizer-h"
        };
        div()
            .id("panel-resizer")
            .class(class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.resize_drag = Some(super::ResizeDrag::Panel);
                    this.focus = FocusArea::Editor;
                    cx.notify();
                }),
            )
            .on_double_click(cx.listener(|this, _, _, cx| {
                this.panel_maximized = false;
                this.panel_h = super::PANEL_H;
                this.schedule_session_save();
                cx.notify();
            }))
    }

    fn render_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let drop_index = self.tab_drag.as_ref().and_then(|drag| {
            (drag.active && drag.drop_group == Some(0))
                .then_some(drag.drop_index)
                .flatten()
        });
        let bar_class = if drop_index.is_some() {
            "tabs-bar drop-target"
        } else {
            "tabs-bar"
        };
        self.reveal_pending_tab(window, 0, false, cx);
        let mut scroll = div().id("tabs-scroll-0").class("tabs-scroll");
        let settings_open = self.settings_open;
        let keybindings_open = self.keybindings_open;
        let diff_open = self.diff_editor.is_some();
        let merge_open = self.merge_editor.is_some();
        let webview_active = self.active_webview.is_some();
        let mut visual = 0usize;
        for i in 0..self.docs.len() {
            if drop_index == Some(visual) {
                scroll = scroll.child(div().class("tab-drop-marker"));
            }
            let active = !settings_open
                && !keybindings_open
                && !diff_open
                && !merge_open
                && !webview_active
                && self.active == Some(i);
            let name = self.doc_display_name(i);
            let dirty = self.docs[i].doc.dirty;
            let lang = self.docs[i].doc.language;
            let icon = self.file_icon_for(lang, self.docs[i].doc.path.as_deref(), &name);
            let class = if active { "tab active" } else { "tab" };
            let mut tab = div()
                .id(format!("tab-{i}"))
                .class(class)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                        this.settings_open = false;
                        this.keybindings_open = false;
                        this.keybinding_recording = None;
                        this.active_webview = None;
                        this.diff_editor = None;
                        this.merge_editor = None;
                        this.activate_doc(i);
                        this.begin_tab_drag(0, i, e.position.x.0, e.position.y.0);
                        cx.notify();
                    }),
                )
                .on_context_menu(cx.listener(
                    move |this, e: &ContextMenuEvent, _, cx| {
                        cx.stop_propagation();
                        this.settings_open = false;
                        this.keybindings_open = false;
                        this.keybinding_recording = None;
                        this.active_webview = None;
                        this.diff_editor = None;
                        this.merge_editor = None;
                        this.activate_doc(i);
                        this.context_menu = Some(super::ContextMenuState {
                            x: e.position.x.0,
                            y: e.position.y.0,
                            target: super::ContextMenuTarget::EditorTab { group: 0, doc: i },
                            submenus: Vec::new(),
                        });
                        cx.notify();
                    },
                ))
                .child(div().class("tab-top"))
                .child(icon)
                .child(span().class("tab-name").child(name));
            if dirty {
                tab = tab.child(div().class("tab-dirty").child(div().class("tab-dirty-dot")));
            }
            tab = tab.child(
                div()
                    .id(format!("tab-close-{i}"))
                    .class("tab-close")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.request_close_tab_in_group(i, 0);
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::CLOSE)),
            );
            scroll = scroll.child(tab);
            visual += 1;
        }
        if drop_index == Some(visual) {
            scroll = scroll.child(div().class("tab-drop-marker"));
        }
        if settings_open {
            let class = if settings_open { "tab active" } else { "tab" };
            scroll = scroll.child(
                div()
                    .id("tab-settings")
                    .class(class)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.open_settings_view(cx);
                        }),
                    )
                    .child(div().class("tab-top"))
                    .child(div().class("icon").child(icons::icon(icons::SETTINGS_GEAR)))
                    .child(span().class("tab-name").child("Settings"))
                    .child(
                        div()
                            .id("tab-close-settings")
                            .class("tab-close")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.settings_open = false;
                                    this.focus = FocusArea::Editor;
                                    cx.notify();
                                }),
                            )
                            .child(icons::icon(icons::CLOSE)),
                    ),
            );
        }
        if keybindings_open {
            scroll = scroll.child(
                div()
                    .id("tab-keybindings")
                    .class("tab active")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.open_keybindings_view(cx);
                        }),
                    )
                    .child(div().class("tab-top"))
                    .child(div().class("icon").child(icons::icon(icons::KEYBOARD)))
                    .child(span().class("tab-name").child("Keyboard Shortcuts"))
                    .child(
                        div()
                            .id("tab-close-keybindings")
                            .class("tab-close")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.close_keybindings_view(cx);
                                }),
                            )
                            .child(icons::icon(icons::CLOSE)),
                    ),
            );
        }
        if diff_open {
            let label = self
                .diff_editor
                .as_ref()
                .map(|e| format!("Diff: {} ↔ {}", e.left_label, e.right_label))
                .unwrap_or_else(|| "Diff".to_string());
            scroll = scroll.child(
                div()
                    .id("tab-diff")
                    .class("tab active")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.focus = FocusArea::Diff;
                            cx.notify();
                        }),
                    )
                    .child(div().class("tab-top"))
                    .child(div().class("icon").child(icons::icon(icons::DIFF)))
                    .child(span().class("tab-name").child(label))
                    .child(
                        div()
                            .id("tab-close-diff")
                            .class("tab-close")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.close_diff_editor(cx);
                                }),
                            )
                            .child(icons::icon(icons::CLOSE)),
                    ),
            );
        }
        if merge_open {
            let label = self
                .merge_editor
                .as_ref()
                .map(|e| format!("Merge: {}", e.result_label))
                .unwrap_or_else(|| "Merge".to_string());
            scroll = scroll.child(
                div()
                    .id("tab-merge")
                    .class("tab active")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.focus = FocusArea::Merge;
                            cx.notify();
                        }),
                    )
                    .child(div().class("tab-top"))
                    .child(div().class("icon").child(icons::icon(icons::GIT_MERGE)))
                    .child(span().class("tab-name").child(label))
                    .child(
                        div()
                            .id("tab-close-merge")
                            .class("tab-close")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.close_merge_editor(cx);
                                }),
                            )
                            .child(icons::icon(icons::CLOSE)),
                    ),
            );
        }
        let webviews: Vec<(String, String)> = self
            .ext_webviews
            .values()
            .map(|panel| (panel.id.clone(), panel.title.clone()))
            .collect();
        for (panel_id, title) in webviews {
            let active = !settings_open
                && !keybindings_open
                && !diff_open
                && !merge_open
                && self.active_webview.as_deref() == Some(panel_id.as_str());
            let class = if active { "tab active" } else { "tab" };
            let pid_click = panel_id.clone();
            let pid_menu = panel_id.clone();
            let pid_close = panel_id.clone();
            scroll = scroll.child(
                div()
                    .id(format!("tab-webview-{panel_id}"))
                    .class(class)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.show_global_webview(&pid_click);
                            cx.notify();
                        }),
                    )
                    .on_context_menu(cx.listener(
                        move |this, e: &ContextMenuEvent, _, cx| {
                            cx.stop_propagation();
                            this.show_global_webview(&pid_menu);
                            this.context_menu = Some(super::ContextMenuState {
                                x: e.position.x.0,
                                y: e.position.y.0,
                                target: super::ContextMenuTarget::WebviewTab {
                                    panel_id: pid_menu.clone(),
                                },
                                submenus: Vec::new(),
                            });
                            cx.notify();
                        },
                    ))
                    .child(div().class("tab-top"))
                    .child(
                        div()
                            .class("icon")
                            .child(icons::icon(icons::GLOBE)),
                    )
                    .child(span().class("tab-name").child(title))
                    .child(
                        div()
                            .id(format!("tab-close-webview-{panel_id}"))
                            .class("tab-close")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.close_ext_webview(&pid_close, cx);
                                }),
                            )
                            .child(icons::icon(icons::CLOSE)),
                    ),
            );
        }
        let tab_doc = if settings_open
            || keybindings_open
            || diff_open
            || merge_open
            || self.active_webview.is_some()
        {
            None
        } else {
            self.active
        };
        div()
            .id("tabs-bar-0")
            .class(bar_class)
            .child(scroll)
            .child(self.render_tab_actions(0, tab_doc, cx))
    }

    fn scope_symbol_header(line: &str) -> Option<String> {
        let trimmed = line.trim_start();
        for kw in [
            "def ", "class ", "async def ", "fn ", "pub fn ", "struct ", "enum ",
            "trait ", "impl ", "function ", "const ", "interface ", "type ",
        ] {
            let Some(rest) = trimmed.strip_prefix(kw) else {
                continue;
            };
            let rest = rest.trim_start();
            let end = rest
                .char_indices()
                .find(|&(_, c)| !(c.is_alphanumeric() || c == '_' || c == '$'))
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            if end > 0 {
                return Some(rest[..end].to_string());
            }
        }
        None
    }

    fn active_scope_symbol_for(&mut self, doc_idx: Option<usize>) -> Option<String> {
        let idx = doc_idx?;
        let cursor_line = self.docs.get(idx)?.doc.cursor().line;
        let version = self.docs[idx].doc.version;
        if let Some(cache) = &self.docs[idx].scope_cache {
            if cache.cursor_line == cursor_line {
                if cache.version == version {
                    return cache.name.clone();
                }
                let changes = self.docs[idx].doc.changes();
                if !changes.is_empty() {
                    let cursor_header = Self::scope_symbol_header(
                        &self.docs[idx].doc.line(cursor_line),
                    )
                    .is_some();
                    let safe = match cache.header_line {
                        Some(header_line) => {
                            !cursor_header
                                && changes
                                    .iter()
                                    .all(|ch| ch.start.line > header_line && ch.end.line > header_line)
                        }
                        None => {
                            !cursor_header
                                && changes.iter().all(|ch| ch.start.line >= cursor_line)
                        }
                    };
                    if safe {
                        let name = cache.name.clone();
                        if let Some(cache) = self.docs[idx].scope_cache.as_mut() {
                            cache.version = version;
                        }
                        return name;
                    }
                }
            }
        }
        let line_count = self.docs[idx].doc.line_count();
        let cursor_line = cursor_line.min(line_count.saturating_sub(1));
        let mut found = None;
        for line_idx in (0..=cursor_line).rev() {
            let line = self.docs[idx].doc.line(line_idx);
            if let Some(name) = Self::scope_symbol_header(&line) {
                found = Some((line_idx, name));
                break;
            }
        }
        let (header_line, name) = match found {
            Some((line, name)) => (Some(line), Some(name)),
            None => (None, None),
        };
        self.docs[idx].scope_cache = Some(ScopeSymbolCache {
            version,
            cursor_line,
            header_line,
            name: name.clone(),
        });
        name
    }

    fn render_breadcrumbs(&mut self, cx: &mut Context<Self>) -> Div {
        let idx = self.active;
        self.render_breadcrumbs_for(idx, 0, cx)
    }

    fn render_breadcrumbs_for(
        &mut self,
        doc_idx: Option<usize>,
        group: usize,
        _cx: &mut Context<Self>,
    ) -> Div {
        let mut crumbs = div().class("breadcrumbs");
        let Some(open) = doc_idx.and_then(|i| self.docs.get(i)) else {
            return crumbs;
        };
        let path = open.doc.path.clone();
        let segments: Vec<String> = match path.as_deref() {
            Some(p) => {
                let rel = self.rel_path(p);
                rel.split('/').map(str::to_string).collect()
            }
            None => vec![self.doc_display_name(doc_idx.unwrap())],
        };
        for (i, seg) in segments.iter().enumerate() {
            if i > 0 {
                crumbs = crumbs.child(span().class("crumb-sep").child("›"));
            }
            crumbs = crumbs.child(span().class("crumb-item").child(seg.clone()));
        }
        let symbol = self.active_scope_symbol_for(doc_idx);
        if let Some(symbol) = symbol {
            let symbol_id = group_scoped_id("breadcrumb-symbol", group);
            crumbs = crumbs
                .child(span().class("crumb-sep").child("›"))
                .child(
                    div()
                        .id(symbol_id)
                        .class("crumb-symbol")
                        .child(span().class("crumb-symbol-badge").child("ƒ"))
                        .child(span().child(symbol)),
                );
        }
        crumbs
    }

    fn welcome_action(id: &'static str, label: &str, key: &str, cx: &mut Context<Self>) -> Div {
        div()
            .id(id)
            .class("welcome-action")
            .on_click(cx.listener(move |this, _, window, cx| {
                this.execute_command(id, window, cx);
            }))
            .child(span().child(label.to_string()))
            .child(span().class("wkey").child(key.to_string()))
    }

    fn render_welcome(&mut self, cx: &mut Context<Self>) -> Div {
        let mut actions = div().class("welcome-actions");
        actions = actions
            .child(Self::welcome_action(
                "file.open_folder",
                "Open Folder...",
                "",
                cx,
            ))
            .child(Self::welcome_action(
                "file.new",
                "New Text File",
                "Ctrl+N",
                cx,
            ))
            .child(Self::welcome_action(
                "view.quick_open",
                "Go to File...",
                "Ctrl+P",
                cx,
            ))
            .child(Self::welcome_action(
                "view.command_palette",
                "Show All Commands",
                "Ctrl+Shift+P",
                cx,
            ))
            .child(Self::welcome_action(
                "view.search",
                "Search",
                "Ctrl+Shift+F",
                cx,
            ));
        div()
            .class("welcome")
            .child(
                img()
                    .class("welcome-logo")
                    .src("assets/icons/bucode-logo.svg"),
            )
            .child(div().class("welcome-title").child("bucode"))
            .child(
                div()
                    .class("welcome-sub")
                    .child("A native code editor built on BUI"),
            )
            .child(actions)
    }

    // ---- viewport ---------------------------------------------------------

    pub(crate) fn render_viewport(&mut self, cx: &mut Context<Self>) -> Div {
        let Some(idx) = self.active else {
            return div().class("editor-viewport");
        };
        self.render_viewport_idx(idx, 0, true, cx)
    }

    pub(crate) fn render_viewport_idx(
        &mut self,
        idx: usize,
        group: usize,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        if idx >= self.docs.len() {
            return div().class("editor-viewport");
        }
        let char_w = self.char_w;
        let gutter_w = self.gutter_w;
        let vp_w = self.geom.vp_w;
        let vp_h = self.geom.vp_h;
        let show_cursor = focused && matches!(self.focus, FocusArea::Editor | FocusArea::Find);
        let line_numbers =
            self.doc_bool_setting(idx, "editor.lineNumbers", self.settings.line_numbers);

        let find_open = self.find.open;
        let find_focus = self.focus == FocusArea::Find;
        let find_query = self.find.query.clone();
        let find_case = self.find.case_sensitive;
        let find_whole_word = self.find.whole_word;
        let find_regex = self.find.regex;
        let find_in_selection = self.find.in_selection;
        let find_preserve_case = self.find.preserve_case;
        let find_index = self.find.index;
        let find_replace_open = self.find.replace_open;
        let find_replace = self.find.replace.clone();
        let find_replace_focus = self.find.focus_replace && find_focus;

        // Snapshot what the layout needs, then compute rows/tokens/find hits.
        let (line_count, scroll_x, scroll_y, cursor, selection) = {
            let open = &self.docs[idx];
            (
                open.doc.line_count(),
                open.scroll_x,
                open.scroll_y,
                open.doc.cursor(),
                open.doc.selection,
            )
        };
        let sel_range = selection.range();
        let extra_selection_ranges: Vec<(Position, Position)> = self.docs[idx]
            .extra_selections
            .iter()
            .filter_map(|s| s.range())
            .collect();
        let render_whitespace = self.doc_render_whitespace(idx);
        let scroll_beyond = self.doc_scroll_beyond_last_line(idx);
        let doc_path = self.docs[idx].doc.path.clone();
        let debug_breakpoints = doc_path
            .as_ref()
            .map(|p| self.debug.breakpoints.for_path(p))
            .unwrap_or_default();
        let debug_exec_line = doc_path
            .as_ref()
            .and_then(|p| self.debug.execution_location(p));
        // The wrap layout is moved out for the frame so the document can be
        // borrowed mutably for syntax highlighting while row data is read.
        let wrap = self.docs[idx].wrap.take();
        let doc_highlights = std::mem::take(&mut self.docs[idx].doc_highlights);
        let doc_links = std::mem::take(&mut self.docs[idx].doc_links);
        let linked_ranges = self.docs[idx].doc.linked_editing_ranges();
        let color_infos = std::mem::take(&mut self.docs[idx].color_infos);
        let row_count = wrap.as_ref().map(|w| w.row_count()).unwrap_or(line_count);
        let first_row =
            ((scroll_y / LINE_H).floor().max(0.0) as usize).min(row_count.saturating_sub(1));
        let visible_rows = (vp_h / LINE_H).ceil() as usize + 2;
        let last_row = (first_row + visible_rows).min(row_count.saturating_sub(1));

        let mut rows: Vec<RowView> = Vec::with_capacity(last_row - first_row + 1);
        // Rows are ordered by line, so consecutive wrapped rows reuse the
        // previous line's string without per-frame hash-map bookkeeping.
        let mut cached_line = usize::MAX;
        let mut cached_text: Rc<String> = Rc::new(String::new());
        let mut cached_len = 0usize;
        for r in first_row..=last_row {
            let (line, start_col, end_col, first_seg, foldable, folded) = if let Some(w) = &wrap {
                match w.row(r) {
                    Some(info) => (
                        info.line,
                        info.start_col,
                        info.end_col,
                        info.first,
                        info.foldable,
                        info.folded,
                    ),
                    None => continue,
                }
            } else {
                // Unwrapped fast path: line end column comes from the rope's
                // cached line lengths (O(log chunks), no char scan). Fold
                // chevrons still come from the cached fold ranges even when no
                // wrap layout is built (the common editing case).
                let foldable = self.docs[idx]
                    .fold_ranges
                    .binary_search_by_key(&r, |range| range.0)
                    .is_ok_and(|i| self.docs[idx].fold_ranges[i].1 > r);
                (r, 0, usize::MAX, true, foldable, false)
            };
            let line_len = if line == cached_line {
                cached_len
            } else {
                let (line_text, len) = self.docs[idx].doc.line_with_len(line);
                cached_line = line;
                cached_len = len;
                cached_text = Rc::new(line_text.into_owned());
                len
            };
            let text = cached_text.clone();
            let end_col = if end_col == usize::MAX { line_len } else { end_col };
            rows.push(RowView {
                row: r,
                line,
                start_col,
                end_col,
                first_seg,
                foldable,
                folded,
                line_len,
                text,
            });
        }
        let first_line = rows.first().map(|r| r.line).unwrap_or(0);
        let last_line = rows.last().map(|r| r.line).unwrap_or(0);
        let bracket_guide_mode = self.doc_bracket_pair_guides(idx);
        let bracket_color_on = self.doc_bool_setting(
            idx,
            "editor.bracketPairColorization.enabled",
            self.settings.bracket_pair_colorization,
        );
        let bracket_info = analyze_brackets(
            &self.docs[idx].doc,
            first_line,
            last_line,
            bracket_color_on,
            bracket_guide_mode != crate::model::settings::BracketPairGuides::Off,
        );
        let bracket_row_empty: [(usize, usize); 0] = [];
        let sticky_headers = if self.doc_bool_setting(
            idx,
            "editor.stickyScroll.enabled",
            self.settings.sticky_scroll,
        ) {
            let max_headers = self.doc_sticky_scroll_max_lines(idx);
            let anchor = rows.iter().find(|rv| !rv.text.trim().is_empty()).map(|rv| {
                let line_text = self.docs[idx].doc.line(rv.line);
                (rv.line, leading_indent_display(&line_text, 512))
            });
            match anchor {
                Some((line, indent)) => {
                    sticky_headers_for(&self.docs[idx].doc, line, indent, max_headers)
                }
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };
        // Find matches first: `find_matches_for` mutably borrows the open
        // document cache. Then borrow the per-line provider overlays (built
        // once when LSP responses arrive) for the rest of the frame.
        let mut find_by_line: HashMap<usize, Vec<(usize, usize, bool)>> = HashMap::new();
        let mut find_count = 0usize;
        let mut find_current = 0usize;
        if find_open && !find_query.is_empty() {
            let matches = self.find_matches_for(idx);
            find_count = matches.len();
            if find_count > 0 {
                find_current = find_index.min(find_count - 1);
                for (mi, m) in matches.iter().enumerate() {
                    if m.end.line < first_line || m.start.line > last_line {
                        continue;
                    }
                    let line_start = m.start.line.max(first_line);
                    let line_end = m.end.line.min(last_line);
                    for line in line_start..=line_end {
                        let sc = if line == m.start.line { m.start.col } else { 0 };
                        let ec = if line == m.end.line {
                            m.end.col
                        } else {
                            self.docs[idx].doc.line_len(line)
                        };
                        if ec <= sc {
                            continue;
                        }
                        find_by_line
                            .entry(line)
                            .or_default()
                            .push((sc, ec, mi == find_current));
                    }
                }
            }
        }
        let bracket_match = self.docs[idx].matching_bracket_cached();
        // Move the per-line provider indexes out for the frame (like the wrap
        // layout above) so immutable map lookups don't conflict with mutable
        // syntax-token highlighting on the document. They are moved back
        // before leaving the render.
        let empty_semantic: HashMap<usize, Vec<SemanticTokenSpan>> = HashMap::new();
        let empty_inlays: HashMap<usize, Vec<InlayHintSpan>> = HashMap::new();
        let empty_lenses: HashMap<usize, Vec<CodeLensSpan>> = HashMap::new();
        let doc_version = self.docs[idx].doc.version;
        let semantic_valid = self.docs[idx]
            .semantic_tokens
            .as_ref()
            .is_some_and(|(v, _)| *v == doc_version);
        let inlays_valid = self.docs[idx]
            .inlay_hints
            .as_ref()
            .is_some_and(|(v, _)| *v == doc_version);
        let lenses_valid = self.docs[idx]
            .code_lenses
            .as_ref()
            .is_some_and(|(v, _)| *v == doc_version);
        let semantic_by_line_owned = std::mem::take(&mut self.docs[idx].semantic_tokens_by_line);
        let inlay_by_line_owned = std::mem::take(&mut self.docs[idx].inlay_hints_by_line);
        let code_lens_by_line_owned = std::mem::take(&mut self.docs[idx].code_lenses_by_line);
        let semantic_by_line = if semantic_valid {
            &semantic_by_line_owned
        } else {
            &empty_semantic
        };
        let inlay_by_line = if inlays_valid {
            &inlay_by_line_owned
        } else {
            &empty_inlays
        };
        let code_lens_by_line = if lenses_valid {
            &code_lens_by_line_owned
        } else {
            &empty_lenses
        };


        let text_left = gutter_w + TEXT_PAD - scroll_x;
        let current_row = if let Some(w) = &wrap {
            w.row_of_position(cursor.line, cursor.col)
                .map(|(r, _)| r)
                .unwrap_or(cursor.line)
        } else {
            cursor.line
        };
        let cursor_hints = inlay_by_line
            .get(&cursor.line)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let cursor_lenses = code_lens_by_line
            .get(&cursor.line)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let cursor_disp = rows
            .get(current_row.saturating_sub(first_row))
            .filter(|rv| rv.row == current_row)
            .map(|rv| {
                segment_disp(rv, cursor.col)
                    + inlay_shift_before(cursor_hints, rv.start_col, cursor.col)
                    + code_lens_shift(cursor_lenses, rv)
            })
            .unwrap_or_else(|| {
                display_col(&self.docs[idx].doc.line(cursor.line), cursor.col)
                    + inlay_shift_before(cursor_hints, 0, cursor.col)
                    + code_lens_shift_total(cursor_lenses)
            });

        let mut layers: Vec<Div> = Vec::new();

        // current line highlight (all visible rows of the cursor's logical line)
        if show_cursor {
            for rv in &rows {
                if rv.line == cursor.line {
                    let y = rv.row as f32 * LINE_H - scroll_y;
                    layers.push(
                        div()
                            .class("current-line")
                            .left(px(gutter_w))
                            .top(px(y))
                            .w(px((vp_w - gutter_w - 14.0).max(10.0)))
                            .h(px(LINE_H)),
                    );
                }
            }
        }

        if let Some(exec) = debug_exec_line {
            for rv in &rows {
                if rv.line == exec {
                    let y = rv.row as f32 * LINE_H - scroll_y;
                    layers.push(
                        div()
                            .id(format!("debug-line-{group}"))
                            .class("debug-line")
                            .left(px(gutter_w))
                            .top(px(y))
                            .w(px((vp_w - gutter_w - 14.0).max(10.0)))
                            .h(px(LINE_H)),
                    );
                }
            }
        }

        // Indentation guides (under selection rects and text). One canvas
        // overlay avoids allocating per-guide divs on every frame.
        if self.doc_bool_setting(idx, "editor.guides.indentation", self.settings.indent_guides) {
            let highlight_active = self.doc_bool_setting(
                idx,
                "editor.guides.highlightActiveIndentation",
                self.settings.highlight_active_indent,
            );
            let char_w_safe = char_w.max(1.0);
            let max_scan_disp = (((scroll_x + vp_w) / char_w_safe).ceil() as usize)
                .saturating_add(TAB_WIDTH)
                .clamp(TAB_WIDTH, MAX_INDENT_SCAN_DISP);
            let active_col = if highlight_active {
                let indent = rows
                    .iter()
                    .find(|rv| rv.first_seg && rv.line == cursor.line)
                    .map(|rv| leading_indent_display(rv.text.as_str(), max_scan_disp))
                    .or_else(|| {
                        let line = self.docs[idx].doc.line(cursor.line);
                        Some(leading_indent_display(&line, max_scan_disp))
                    })
                    .unwrap_or(0);
                active_indent_guide_col(indent)
            } else {
                None
            };
            let min_disp = ((scroll_x - TEXT_PAD).max(0.0) / char_w_safe).floor() as usize;
            let first_stop = min_disp.div_ceil(TAB_WIDTH) * TAB_WIDTH;
            let mut guides: Vec<(f32, f32, bool)> = Vec::new();
            for rv in &rows {
                if !rv.first_seg {
                    continue;
                }
                let indent = leading_indent_display(rv.text.as_str(), max_scan_disp);
                if indent == 0 {
                    continue;
                }
                let y = rv.row as f32 * LINE_H - scroll_y;
                let mut stop = first_stop;
                let mut emitted = 0usize;
                while stop < indent && emitted < MAX_GUIDES_PER_ROW {
                    let x = text_left + stop as f32 * char_w;
                    if x > vp_w {
                        break;
                    }
                    if x >= gutter_w - 0.5 {
                        guides.push((x, y, active_col == Some(stop)));
                    }
                    stop += TAB_WIDTH;
                    emitted += 1;
                }
            }
            if !guides.is_empty() {
                let (guide_color, active_color) = indent_guide_colors(&self.active_color_theme);
                let guide_id = group_scoped_id("editor-guides", group);
                layers.push(
                    canvas(move |bounds, painter| {
                        for &(gx, gy, active) in &guides {
                            painter.fill(
                                Bounds {
                                    origin: point(bounds.origin.x + gx, bounds.origin.y + gy),
                                    size: size(1.0, LINE_H),
                                },
                                if active { active_color } else { guide_color },
                            );
                        }
                    })
                    .id(guide_id)
                    .class("editor-guides"),
                );
            }
        }

        // Bracket-pair guides connecting matching pairs across lines. Pairs are
        // computed once for the bounded viewport window and drawn on one canvas.
        if bracket_guide_mode != crate::model::settings::BracketPairGuides::Off
            && !bracket_info.pairs.is_empty()
        {
            let colors = bracket_pair_colors(&self.active_color_theme);
            let active_only =
                bracket_guide_mode == crate::model::settings::BracketPairGuides::Active;
            let mut segments: Vec<(f32, f32, f32, Rgba)> = Vec::new();
            for pair in &bracket_info.pairs {
                let contains_cursor = (pair.open_line, pair.open_col) <= (cursor.line, cursor.col)
                    && (cursor.line, cursor.col) <= (pair.close_line, pair.close_col);
                if active_only && !contains_cursor {
                    continue;
                }
                let open_row = match &wrap {
                    Some(w) => w
                        .row_of_position(pair.open_line, pair.open_col)
                        .map(|(r, _)| r)
                        .unwrap_or(pair.open_line),
                    None => pair.open_line,
                };
                let close_row = match &wrap {
                    Some(w) => w
                        .row_of_position(pair.close_line, pair.close_col)
                        .map(|(r, _)| r)
                        .unwrap_or(pair.close_line),
                    None => pair.close_line,
                };
                let y0 = (open_row as f32 * LINE_H - scroll_y).max(0.0);
                let y1 = ((close_row + 1) as f32 * LINE_H - scroll_y).min(vp_h);
                if y1 <= 0.0 || y0 >= vp_h || y1 <= y0 {
                    continue;
                }
                let open_text = self.docs[idx].doc.line(pair.open_line);
                let disp = display_col(&open_text, pair.open_col);
                let x = gutter_w + TEXT_PAD + disp as f32 * char_w - scroll_x;
                if x < gutter_w - 0.5 || x > vp_w {
                    continue;
                }
                let base = colors[pair.color % 6];
                let color = if contains_cursor {
                    base.opacity(0.95)
                } else {
                    base.opacity(0.45)
                };
                segments.push((x, y0, y1, color));
            }
            if !segments.is_empty() {
                let guide_id = group_scoped_id("editor-bracket-guides", group);
                layers.push(
                    canvas(move |bounds, painter| {
                        for &(gx, gy0, gy1, color) in &segments {
                            painter.fill(
                                Bounds {
                                    origin: point(bounds.origin.x + gx, bounds.origin.y + gy0),
                                    size: size(1.0, gy1 - gy0),
                                },
                                color,
                            );
                        }
                    })
                    .id(guide_id)
                    .class("editor-bracket-guides"),
                );
            }
        }

        // Rulers: full-height vertical lines at configured columns. Drawn on
        // one canvas overlay and culled to the visible viewport range.
        let ruler_cols = self.doc_rulers(idx);
        if !ruler_cols.is_empty() {
            let char_w_safe = char_w.max(1.0);
            let base_x = gutter_w + TEXT_PAD - scroll_x;
            let mut ruler_xs: Vec<f32> = Vec::with_capacity(ruler_cols.len());
            for &col in ruler_cols.iter() {
                let x = base_x + col as f32 * char_w_safe;
                if x >= gutter_w && x <= vp_w {
                    ruler_xs.push(x);
                }
            }
            if !ruler_xs.is_empty() {
                let ruler_rgba = ruler_color(&self.active_color_theme);
                let ruler_id = group_scoped_id("editor-rulers", group);
                layers.push(
                    canvas(move |bounds, painter| {
                        for &rx in &ruler_xs {
                            painter.fill(
                                Bounds {
                                    origin: point(bounds.origin.x + rx, bounds.origin.y),
                                    size: size(1.0, bounds.size.height),
                                },
                                ruler_rgba,
                            );
                        }
                    })
                    .id(ruler_id)
                    .class("editor-rulers"),
                );
            }
        }

        // selection and find highlight rectangles (under the text)
        let mut rects: Vec<Div> = Vec::new();
        let extra_selection_count = self.docs[idx].extra_selections.len();
        for rv in &rows {
            let y = rv.row as f32 * LINE_H - scroll_y;
            let hints = inlay_by_line
                .get(&rv.line)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let lenses = code_lens_by_line
                .get(&rv.line)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if let Some((s, e)) = sel_range {
                if rv.line >= s.line && rv.line <= e.line {
                    let sc_raw = if rv.line == s.line { s.col } else { 0 };
                    let ec_raw = if rv.line == e.line {
                        e.col
                    } else {
                        rv.line_len
                    };
                    let sc = sc_raw.max(rv.start_col);
                    let ec = ec_raw.min(rv.end_col);
                    let empty_full = rv.line_len == 0 && rv.line < e.line;
                    if ec > sc || empty_full {
                        let d0 = segment_disp(rv, sc)
                            + inlay_shift_before(hints, rv.start_col, sc)
                            + code_lens_shift(lenses, rv);
                        let d1 = segment_disp(rv, ec)
                            + inlay_shift_before(hints, rv.start_col, ec)
                            + code_lens_shift(lenses, rv);
                        let x = gutter_w + TEXT_PAD + d0 as f32 * char_w - scroll_x;
                        let w = ((d1.saturating_sub(d0)) as f32 * char_w).max(4.0);
                        rects.push(
                            div()
                                .class("sel")
                                .left(px(x))
                                .top(px(y))
                                .w(px(w))
                                .h(px(LINE_H)),
                        );
                    }
                }
            }
            for si in 0..extra_selection_count {
                let Some((s, e)) = self.docs[idx].extra_selections[si].range() else {
                    continue;
                };
                if rv.line < s.line || rv.line > e.line {
                    continue;
                }
                let sc_raw = if rv.line == s.line { s.col } else { 0 };
                let ec_raw = if rv.line == e.line {
                    e.col
                } else {
                    rv.line_len
                };
                let sc = sc_raw.max(rv.start_col);
                let ec = ec_raw.min(rv.end_col);
                let empty_full = rv.line_len == 0 && rv.line < e.line;
                if ec > sc || empty_full {
                    let d0 = segment_disp(rv, sc)
                        + inlay_shift_before(hints, rv.start_col, sc)
                        + code_lens_shift(lenses, rv);
                    let d1 = segment_disp(rv, ec)
                        + inlay_shift_before(hints, rv.start_col, ec)
                        + code_lens_shift(lenses, rv);
                    let x = gutter_w + TEXT_PAD + d0 as f32 * char_w - scroll_x;
                    let w = ((d1.saturating_sub(d0)) as f32 * char_w).max(4.0);
                    rects.push(
                        div()
                            .class("sel sel-extra")
                            .left(px(x))
                            .top(px(y))
                            .w(px(w))
                            .h(px(LINE_H)),
                    );
                }
            }
            if let Some(hits) = find_by_line.get(&rv.line) {
                for (sc0, ec0, is_current) in hits {
                    if *ec0 <= rv.start_col || *sc0 >= rv.end_col {
                        continue;
                    }
                    let sc = (*sc0).max(rv.start_col);
                    let ec = (*ec0).min(rv.end_col);
                    let d0 = segment_disp(rv, sc)
                        + inlay_shift_before(hints, rv.start_col, sc)
                        + code_lens_shift(lenses, rv);
                    let d1 = (segment_disp(rv, ec)
                        + inlay_shift_before(hints, rv.start_col, ec)
                        + code_lens_shift(lenses, rv))
                        .max(d0 + 1);
                    let x = gutter_w + TEXT_PAD + d0 as f32 * char_w - scroll_x;
                    let w = (d1 - d0) as f32 * char_w;
                    let class = if *is_current {
                        "find-current"
                    } else {
                        "find-match"
                    };
                    rects.push(
                        div()
                            .class(class)
                            .left(px(x))
                            .top(px(y))
                            .w(px(w))
                            .h(px(LINE_H)),
                    );
                }
            }
        }
        // Provider document highlights (background fills under the text),
        // linked-editing boxes and document-link underlines. Wrapped rows
        // intersect the range the same way selection and find rects do.
        let mut highlight_seen: HashMap<usize, usize> = HashMap::new();
        let mut link_seen: HashMap<usize, usize> = HashMap::new();
        let mut linked_seen: HashMap<usize, usize> = HashMap::new();
        for rv in &rows {
            let y = rv.row as f32 * LINE_H - scroll_y;
            let hints = inlay_by_line
                .get(&rv.line)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let lenses = code_lens_by_line
                .get(&rv.line)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            for (li, &(start, end)) in linked_ranges.iter().enumerate() {
                let sl = start.line;
                let el = end.line;
                if rv.line < sl || rv.line > el {
                    continue;
                }
                let sc_raw = if rv.line == sl { start.col } else { 0 };
                let ec_raw = if rv.line == el { end.col } else { rv.line_len };
                if ec_raw <= rv.start_col || sc_raw >= rv.end_col {
                    continue;
                }
                let sc = sc_raw.max(rv.start_col);
                let ec = ec_raw.min(rv.end_col);
                if ec <= sc {
                    continue;
                }
                let d0 = segment_disp(rv, sc)
                    + inlay_shift_before(hints, rv.start_col, sc)
                    + code_lens_shift(lenses, rv);
                let d1 = segment_disp(rv, ec)
                    + inlay_shift_before(hints, rv.start_col, ec)
                    + code_lens_shift(lenses, rv);
                let d1 = d1.max(d0 + 1);
                let x = gutter_w + TEXT_PAD + d0 as f32 * char_w - scroll_x;
                let w = (d1 - d0) as f32 * char_w;
                let seen = linked_seen.entry(li).or_insert(0);
                let id = if group == 0 {
                    if *seen == 0 {
                        format!("doc-linked-{li}")
                    } else {
                        format!("doc-linked-{li}-{}", rv.row)
                    }
                } else if *seen == 0 {
                    format!("doc-linked-{li}-g{group}")
                } else {
                    format!("doc-linked-{li}-{}-g{group}", rv.row)
                };
                *seen += 1;
                let class = if li == 0 {
                    "doc-linked doc-linked-reference"
                } else {
                    "doc-linked"
                };
                rects.push(
                    div()
                        .id(id)
                        .class(class)
                        .left(px(x))
                        .top(px(y))
                        .w(px(w))
                        .h(px(LINE_H)),
                );
            }
            for (hi, hl) in doc_highlights.iter().enumerate() {
                let sl = hl.range.start.line as usize;
                let el = hl.range.end.line as usize;
                if rv.line < sl || rv.line > el {
                    continue;
                }
                let sc_raw = if rv.line == sl {
                    char_col_from_utf16(&rv.text, hl.range.start.character)
                } else {
                    0
                };
                let ec_raw = if rv.line == el {
                    char_col_from_utf16(&rv.text, hl.range.end.character)
                } else {
                    rv.line_len
                };
                if ec_raw <= rv.start_col || sc_raw >= rv.end_col {
                    continue;
                }
                let sc = sc_raw.max(rv.start_col);
                let ec = ec_raw.min(rv.end_col);
                if ec <= sc {
                    continue;
                }
                let d0 = segment_disp(rv, sc)
                    + inlay_shift_before(hints, rv.start_col, sc)
                    + code_lens_shift(lenses, rv);
                let d1 = segment_disp(rv, ec)
                    + inlay_shift_before(hints, rv.start_col, ec)
                    + code_lens_shift(lenses, rv);
                let d1 = d1.max(d0 + 1);
                let x = gutter_w + TEXT_PAD + d0 as f32 * char_w - scroll_x;
                let w = (d1 - d0) as f32 * char_w;
                let seen = highlight_seen.entry(hi).or_insert(0);
                let id = if group == 0 {
                    if *seen == 0 {
                        format!("doc-highlight-{hi}")
                    } else {
                        format!("doc-highlight-{hi}-{}", rv.row)
                    }
                } else if *seen == 0 {
                    format!("doc-highlight-{hi}-g{group}")
                } else {
                    format!("doc-highlight-{hi}-{}-g{group}", rv.row)
                };
                *seen += 1;
                let class = if hl.kind == 3 {
                    "doc-highlight doc-highlight-write"
                } else {
                    "doc-highlight"
                };
                rects.push(
                    div()
                        .id(id)
                        .class(class)
                        .left(px(x))
                        .top(px(y))
                        .w(px(w))
                        .h(px(LINE_H)),
                );
            }
            for (li, link) in doc_links.iter().enumerate() {
                let sl = link.range.start.line as usize;
                let el = link.range.end.line as usize;
                if rv.line < sl || rv.line > el {
                    continue;
                }
                let sc_raw = if rv.line == sl {
                    char_col_from_utf16(&rv.text, link.range.start.character)
                } else {
                    0
                };
                let ec_raw = if rv.line == el {
                    char_col_from_utf16(&rv.text, link.range.end.character)
                } else {
                    rv.line_len
                };
                if ec_raw <= rv.start_col || sc_raw >= rv.end_col {
                    continue;
                }
                let sc = sc_raw.max(rv.start_col);
                let ec = ec_raw.min(rv.end_col);
                if ec <= sc {
                    continue;
                }
                let d0 = segment_disp(rv, sc)
                    + inlay_shift_before(hints, rv.start_col, sc)
                    + code_lens_shift(lenses, rv);
                let d1 = segment_disp(rv, ec)
                    + inlay_shift_before(hints, rv.start_col, ec)
                    + code_lens_shift(lenses, rv);
                let d1 = d1.max(d0 + 1);
                let x = gutter_w + TEXT_PAD + d0 as f32 * char_w - scroll_x;
                let w = (d1 - d0) as f32 * char_w;
                let seen = link_seen.entry(li).or_insert(0);
                let id = if group == 0 {
                    if *seen == 0 {
                        format!("doc-link-{li}")
                    } else {
                        format!("doc-link-{li}-{}", rv.row)
                    }
                } else if *seen == 0 {
                    format!("doc-link-{li}-g{group}")
                } else {
                    format!("doc-link-{li}-{}-g{group}", rv.row)
                };
                *seen += 1;
                rects.push(
                    div()
                        .id(id)
                        .class("doc-link")
                        .left(px(x))
                        .top(px(y + LINE_H - 2.0))
                        .w(px(w))
                        .h(px(2.0)),
                );
            }
        }
        let (lsp_diags, task_diags) = match self.docs[idx].doc.path.as_deref() {
            Some(path) => self.diagnostic_slices(path),
            None => (&[][..], &[][..]),
        };
        for diag in lsp_diags.iter().chain(task_diags.iter()) {
            let sl = diag.range.start.line as usize;
            let el = diag.range.end.line as usize;
            if el < first_line || sl > last_line {
                continue;
            }
            for rv in &rows {
                if rv.line < sl || rv.line > el {
                    continue;
                }
                let sc_raw = if rv.line == sl {
                    char_col_from_utf16(&rv.text, diag.range.start.character)
                } else {
                    0
                };
                let ec_raw = if rv.line == el {
                    char_col_from_utf16(&rv.text, diag.range.end.character)
                } else {
                    rv.line_len
                };
                let is_point = ec_raw <= sc_raw;
                if is_point {
                    if sc_raw < rv.start_col || sc_raw > rv.end_col {
                        continue;
                    }
                } else if ec_raw <= rv.start_col || sc_raw >= rv.end_col {
                    continue;
                }
                let sc = sc_raw.max(rv.start_col);
                let ec = if is_point {
                    sc
                } else {
                    ec_raw.min(rv.end_col)
                };
                let hints = inlay_by_line
                    .get(&rv.line)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let lenses = code_lens_by_line
                    .get(&rv.line)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let d0 = segment_disp(rv, sc)
                    + inlay_shift_before(hints, rv.start_col, sc)
                    + code_lens_shift(lenses, rv);
                let d1 = if is_point {
                    d0 + 1
                } else {
                    (segment_disp(rv, ec)
                        + inlay_shift_before(hints, rv.start_col, ec)
                        + code_lens_shift(lenses, rv))
                        .max(d0 + 1)
                };
                let x = gutter_w + TEXT_PAD + d0 as f32 * char_w - scroll_x;
                let w = (d1 - d0) as f32 * char_w;
                let y = rv.row as f32 * LINE_H - scroll_y;
                rects.push(
                    div()
                        .class(format!("squiggle sev-{}", diag.severity_code()))
                        .left(px(x))
                        .top(px(y + LINE_H - 3.0))
                        .w(px(w)),
                );
            }
        }
        if let Some((open_pos, close_pos)) = bracket_match {
            for (bi, pos) in [open_pos, close_pos].iter().enumerate() {
                let mapped = if let Some(w) = &wrap {
                    w.row_of_position(pos.line, pos.col)
                        .map(|(r, _)| (r, pos.col))
                } else {
                    Some((pos.line, pos.col))
                };
                let Some((row_idx, col)) = mapped else {
                    continue;
                };
                if row_idx < first_row || row_idx > last_row {
                    continue;
                }
                let Some(rv) = rows.get(row_idx - first_row) else {
                    continue;
                };
                if rv.row != row_idx {
                    continue;
                }
                let hints = inlay_by_line
                    .get(&rv.line)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let lenses = code_lens_by_line
                    .get(&rv.line)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let dcol = segment_disp(rv, col)
                    + inlay_shift_before(hints, rv.start_col, col)
                    + code_lens_shift(lenses, rv);
                let x = gutter_w + TEXT_PAD + dcol as f32 * char_w - scroll_x;
                let y = row_idx as f32 * LINE_H - scroll_y;
                let id = if group == 0 {
                    format!("bracket-match-{bi}")
                } else {
                    format!("bracket-match-{bi}-g{group}")
                };
                rects.push(
                    div()
                        .id(id)
                        .class("bracket-match")
                        .left(px(x))
                        .top(px(y))
                        .w(px(char_w))
                        .h(px(LINE_H - 2.0)),
                );
            }
        }
        layers.extend(rects);

        // visible rows: tokens become colored spans
        let mut line_els: Vec<Div> = Vec::new();
        let mut lens_els: Vec<Div> = Vec::new();
        let mut numbers: Vec<Div> = Vec::new();
        for rv in &rows {
            let y = rv.row as f32 * LINE_H - scroll_y;
            let ws_row = WsRow::for_row(
                rv,
                sel_range,
                &extra_selection_ranges,
                render_whitespace,
            );
            let bracket_row = bracket_info
                .colors
                .get(&rv.line)
                .map(Vec::as_slice)
                .unwrap_or(&bracket_row_empty);
            let tokens = self.docs[idx].doc.highlight_line_ref(rv.line);
            let semantic = semantic_by_line
                .get(&rv.line)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let start_byte = if rv.start_col == 0 {
                0
            } else {
                byte_of_col(&rv.text, rv.start_col)
            };
            let end_byte = if rv.end_col == rv.line_len {
                rv.text.len()
            } else {
                byte_of_col(&rv.text, rv.end_col)
            };
            let line_inlays = inlay_by_line
                .get(&rv.line)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let row_hints: Vec<(usize, usize, &InlayHintSpan)> = line_inlays
                .iter()
                .enumerate()
                .filter_map(|(idx, hint)| {
                    let include = (hint.col >= rv.start_col && hint.col < rv.end_col)
                        || (hint.col == rv.line_len && rv.end_col == rv.line_len);
                    if !include {
                        return None;
                    }
                    let byte = byte_of_col(&rv.text, hint.col.min(rv.line_len))
                        .clamp(start_byte, end_byte);
                    Some((byte, idx, hint))
                })
                .collect();

            let mut spans: Vec<AnyElement> = Vec::new();
            let mut disp = 0usize;
            let row_lenses = if rv.first_seg && rv.start_col == 0 {
                code_lens_by_line
                    .get(&rv.line)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            } else {
                &[]
            };
            let lens_shift_cells: usize = row_lenses.iter().map(code_lens_width).sum();
            let mut lens_x = text_left;
            for (lens_idx, lens) in row_lenses.iter().enumerate() {
                if lens.command.is_empty() {
                    continue;
                }
                let command = lens.command.clone();
                let arguments = lens.arguments.clone();
                let title = format!("▶ {}", lens.title);
                let id = if group == 0 {
                    format!("code-lens-{}-{}", rv.line, lens_idx)
                } else {
                    format!("code-lens-{}-{}-g{}", rv.line, lens_idx, group)
                };
                lens_els.push(
                    div()
                        .id(id)
                        .class("code-lens")
                        .left(px(lens_x))
                        .top(px(y))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.focus = FocusArea::Editor;
                            this.execute_code_lens_command(&command, arguments.clone(), window, cx);
                        }))
                        .child(title),
                );
                lens_x += code_lens_width(lens) as f32 * char_w;
            }
            if row_hints.is_empty() && semantic.is_empty() {
                let emit = |s: usize,
                            e: usize,
                            style: Option<SpanStyle>,
                            spans: &mut Vec<AnyElement>,
                            disp: &mut usize| {
                    push_expanded_chunk(
                        spans,
                        &rv.text,
                        s,
                        e,
                        disp,
                        style.unwrap_or(SpanStyle::INHERIT),
                        None,
                        &ws_row,
                        bracket_row,
                    );
                };
                let mut run_style: Option<SpanStyle> = None;
                let mut run_start = start_byte;
                let mut run_end = start_byte;
                for tok in tokens {
                    let ts = tok.start.max(start_byte).min(end_byte);
                    let te = tok.end.min(end_byte).max(ts);
                    if te <= ts {
                        continue;
                    }
                    let style = token_style(tok.kind);
                    if run_style.is_none() {
                        run_start = start_byte;
                        run_end = te;
                        run_style = Some(style);
                    } else if run_style == Some(style) {
                        run_end = te;
                    } else {
                        emit(run_start, run_end, run_style, &mut spans, &mut disp);
                        run_start = run_end;
                        run_end = te;
                        run_style = Some(style);
                    }
                }
                if let Some(style) = run_style {
                    run_end = end_byte.max(run_end);
                    emit(run_start, run_end, Some(style), &mut spans, &mut disp);
                } else if start_byte < end_byte {
                    emit(start_byte, end_byte, None, &mut spans, &mut disp);
                }
            } else if row_hints.is_empty() {
                for run in build_line_runs(tokens, semantic, start_byte, end_byte, rv.line) {
                    if run.end <= run.start {
                        continue;
                    }
                    let id = run.sem.map(|sem_idx| {
                        if group == 0 {
                            format!("sem-token-{}-{}", rv.row, sem_idx)
                        } else {
                            format!("sem-token-{}-{}-g{}", rv.row, sem_idx, group)
                        }
                    });
                    push_expanded_chunk(
                        &mut spans,
                        &rv.text,
                        run.start,
                        run.end,
                        &mut disp,
                        run.style,
                        id,
                        &ws_row,
                        bracket_row,
                    );
                }
            } else {
                let runs = build_line_runs(tokens, semantic, start_byte, end_byte, rv.line);
                let mut boundaries: Vec<usize> = vec![start_byte, end_byte];
                for run in &runs {
                    boundaries.push(run.start);
                    boundaries.push(run.end);
                }
                for &(byte, _, _) in &row_hints {
                    boundaries.push(byte);
                }
                boundaries.sort_unstable();
                boundaries.dedup();
                let mut hint_ptr = 0usize;
                let mut run_idx = 0usize;
                for interval in boundaries.windows(2) {
                    let s = interval[0];
                    let e = interval[1];
                    while hint_ptr < row_hints.len() && row_hints[hint_ptr].0 <= s {
                        let (_, idx, hint) = row_hints[hint_ptr];
                        emit_inlay_hint(
                            &mut spans,
                            &mut disp,
                            group,
                            rv.row,
                            rv.line,
                            idx,
                            hint,
                            cx,
                        );
                        hint_ptr += 1;
                    }
                    if e <= s {
                        continue;
                    }
                    while run_idx < runs.len() && runs[run_idx].end <= s {
                        run_idx += 1;
                    }
                    let (style, sem, run_start) = runs
                        .get(run_idx)
                        .filter(|run| run.start <= s && run.end >= e)
                        .map(|run| (run.style, run.sem, run.start))
                        .unwrap_or((SpanStyle::INHERIT, None, s));
                    let id = sem.map(|sem_idx| {
                        if group == 0 {
                            if s == run_start {
                                format!("sem-token-{}-{}", rv.row, sem_idx)
                            } else {
                                format!("sem-token-{}-{}-{}", rv.row, sem_idx, s)
                            }
                        } else if s == run_start {
                            format!("sem-token-{}-{}-g{}", rv.row, sem_idx, group)
                        } else {
                            format!("sem-token-{}-{}-{}-g{}", rv.row, sem_idx, s, group)
                        }
                    });
                    push_expanded_chunk(
                        &mut spans,
                        &rv.text,
                        s,
                        e,
                        &mut disp,
                        style,
                        id,
                        &ws_row,
                        bracket_row,
                    );
                }
                while hint_ptr < row_hints.len() && row_hints[hint_ptr].0 <= end_byte {
                    let (_, idx, hint) = row_hints[hint_ptr];
                    emit_inlay_hint(
                        &mut spans,
                        &mut disp,
                        group,
                        rv.row,
                        rv.line,
                        idx,
                        hint,
                        cx,
                    );
                    hint_ptr += 1;
                }
            }

            // Row ids are only needed for wrap/fold tests and debugging;
            // skipping them on the unwrapped fast path keeps per-frame BUI
            // element bookkeeping minimal for large files.
            let line_left = text_left + lens_shift_cells as f32 * char_w;
            let mut line_el = if wrap.is_some() {
                let row_id = if group == 0 {
                    format!("code-row-{}", rv.row)
                } else {
                    format!("code-row-{}-g{}", rv.row, group)
                };
                div()
                    .id(row_id)
                    .class("code-line code")
                    .top(px(y))
                    .left(px(line_left))
            } else {
                div()
                    .class("code-line code")
                    .top(px(y))
                    .left(px(line_left))
            };
            line_el = line_el.children(spans);
            if rv.folded {
                line_el = line_el.child(span().class("fold-ellipsis").child("…"));
            }
            line_els.push(line_el);

            if rv.first_seg && rv.foldable {
                let fold_id = if group == 0 {
                    format!("fold-toggle-{}", rv.line)
                } else {
                    format!("fold-toggle-{}-g{}", rv.line, group)
                };
                numbers.push(
                    div()
                        .id(fold_id)
                        .class(format!(
                            "fold-chevron{}",
                            if rv.folded { " collapsed" } else { "" }
                        ))
                        .top(px(y))
                        .child(icons::icon(if rv.folded {
                            icons::CHEVRON_RIGHT
                        } else {
                            icons::CHEVRON_DOWN
                        })),
                );
            }

            if line_numbers && rv.first_seg {
                let num_class = if rv.line == cursor.line && show_cursor {
                    "line-number current"
                } else {
                    "line-number"
                };
                numbers.push(
                    div()
                        .class(num_class)
                        .top(px(y))
                        .w(px(gutter_w))
                        .child(format!("{}", rv.line + 1)),
                );
            }
            if rv.first_seg && debug_exec_line == Some(rv.line) {
                let mut arrow = div()
                    .id(format!("debug-arrow-{group}"))
                    .class("debug-arrow")
                    .top(px(y))
                    .child(icons::icon(icons::DEBUG_START));
                if group == 0 {
                    arrow = arrow.child(
                        div()
                            .id("debug-paused-arrow")
                            .class("debug-arrow-inner"),
                    );
                }
                numbers.push(arrow);
            }
            if rv.first_seg {
                if let Some(bp) = debug_breakpoints.iter().find(|bp| bp.line == rv.line) {
                    let class = if !bp.enabled {
                        "breakpoint-dot disabled"
                    } else if !bp.verified {
                        "breakpoint-dot unverified"
                    } else {
                        "breakpoint-dot verified"
                    };
                    let mut dot = div()
                        .id(format!("breakpoint-{group}-{}", rv.line))
                        .class(class)
                        .top(px(y + 5.0));
                    if group == 0 {
                        dot = dot.child(
                            div()
                                .id(format!("breakpoint-{}", rv.line))
                                .class("breakpoint-inner"),
                        );
                    }
                    numbers.push(dot);
                }
            }
        }
        layers.extend(line_els);
        layers.extend(lens_els);

        // Provider-reported color decorators: clickable swatches at the start
        // of each color range on visible rows.
        let swatch_size = (LINE_H - 5.0).min(12.0);
        for (ci, info) in color_infos.iter().enumerate() {
            let line = info.range.start.line as usize;
            let Some(rv) = rows.iter().find(|rv| {
                if rv.line != line {
                    return false;
                }
                let col =
                    char_col_from_utf16(&rv.text, info.range.start.character).min(rv.line_len);
                (col >= rv.start_col && col < rv.end_col)
                    || (col == rv.end_col && rv.end_col == rv.line_len)
            }) else {
                continue;
            };
            let col = char_col_from_utf16(&rv.text, info.range.start.character).min(rv.line_len);
            let dcol = segment_disp(rv, col);
            let x = gutter_w + TEXT_PAD + dcol as f32 * char_w - scroll_x;
            let y = rv.row as f32 * LINE_H - scroll_y;
            let c = info.color;
            let swatch_id = if group == 0 {
                format!("color-swatch-{ci}")
            } else {
                format!("color-swatch-{ci}-g{group}")
            };
            layers.push(
                div()
                    .id(swatch_id)
                    .class("color-swatch")
                    .left(px(x))
                    .top(px(y + (LINE_H - swatch_size) / 2.0))
                    .w(px(swatch_size))
                    .h(px(swatch_size))
                    .bg(Rgba {
                        r: c.red.clamp(0.0, 1.0),
                        g: c.green.clamp(0.0, 1.0),
                        b: c.blue.clamp(0.0, 1.0),
                        a: c.alpha.clamp(0.0, 1.0),
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.lsp_request_color_presentation(idx, ci);
                            cx.notify();
                        }),
                    ),
            );
        }

        // inline breakpoints (column-specific)
        for bp in &debug_breakpoints {
            let Some(column) = bp.column else {
                continue;
            };
            let Some(rv) = rows
                .iter()
                .find(|rv| rv.line == bp.line && rv.first_seg)
            else {
                continue;
            };
            let y = rv.row as f32 * LINE_H - scroll_y;
            if y + LINE_H < 0.0 || y > vp_h {
                continue;
            }
            let dcol = segment_disp(rv, column);
            let x = gutter_w + TEXT_PAD + dcol as f32 * char_w - scroll_x;
            let class = if !bp.enabled {
                "inline-breakpoint-dot disabled"
            } else if !bp.verified {
                "inline-breakpoint-dot unverified"
            } else {
                "inline-breakpoint-dot verified"
            };
            let dot_id = if group == 0 {
                format!("inline-breakpoint-{}-{}", bp.line, column)
            } else {
                format!("inline-breakpoint-{}-{}-g{}", bp.line, column, group)
            };
            layers.push(
                div()
                    .id(dot_id)
                    .class(class)
                    .left(px(x - 4.0))
                    .top(px(y + 5.0)),
            );
        }

        // inline completion ghost text
        let ghost_text = if focused && show_cursor {
            self.inline_completion.as_ref().and_then(|state| {
                let path_ok = doc_path.as_ref().is_some_and(|path| {
                    Self::diag_key(path) == Self::diag_key(&state.path)
                });
                if !path_ok || state.pos != cursor || state.version != self.docs[idx].doc.version {
                    return None;
                }
                let item = state.items.get(state.selected)?;
                let text = if item.snippet {
                    expand_snippet(&item.insert_text)
                } else {
                    item.insert_text.clone()
                };
                if text.is_empty() {
                    None
                } else {
                    Some(text)
                }
            })
        } else {
            None
        };
        if let Some(text) = ghost_text {
            if current_row >= first_row && current_row <= last_row {
                let y = current_row as f32 * LINE_H - scroll_y;
                let x = gutter_w + TEXT_PAD + cursor_disp as f32 * char_w - scroll_x;
                let id = if group == 0 {
                    "inline-ghost".to_string()
                } else {
                    format!("inline-ghost-{group}")
                };
                layers.push(
                    div()
                        .id(id)
                        .class("inline-ghost")
                        .left(px(x))
                        .top(px(y))
                        .child(text),
                );
            }
        }

        // cursor
        let doc_version = self.docs[idx].doc.version;
        let prev_cursor = self.docs[idx].cursor_anim_last;
        let explicit_move = prev_cursor
            .is_some_and(|(v, pos)| v == doc_version && pos != cursor);
        self.docs[idx].cursor_anim_last = Some((doc_version, cursor));
        let smooth_caret = match self.doc_cursor_smooth_caret_animation(idx) {
            CursorSmoothCaretAnimation::Off => false,
            CursorSmoothCaretAnimation::Explicit => explicit_move,
            CursorSmoothCaretAnimation::On => true,
        };
        if show_cursor && current_row >= first_row && current_row <= last_row {
            let y = current_row as f32 * LINE_H - scroll_y;
            let x = gutter_w + TEXT_PAD + cursor_disp as f32 * char_w - scroll_x;
            let cursor_id = group_scoped_id("editor-cursor", group);
            layers.push(
                div()
                    .id(cursor_id)
                    .class(if smooth_caret { "cursor smooth" } else { "cursor" })
                    .left(px(x))
                    .top(px(y))
                    .h(px(LINE_H - 2.0))
                    .w(px(2.0)),
            );
        }

        // extra cursors (multi-cursor): point cursors plus the active end of
        // each extra selection.
        let extra_cursor_count = self.docs[idx].extra_cursors.len();
        for extra_idx in 0..(extra_cursor_count + extra_selection_count) {
            let pos = if extra_idx < extra_cursor_count {
                self.docs[idx].extra_cursors[extra_idx]
            } else {
                self.docs[idx].extra_selections[extra_idx - extra_cursor_count].cursor
            };
            let row_idx = if let Some(w) = &wrap {
                match w.row_of_position(pos.line, pos.col) {
                    Some((r, _)) => r,
                    None => continue,
                }
            } else {
                pos.line
            };
            if row_idx < first_row || row_idx > last_row {
                continue;
            }
            let Some(rv) = rows.get(row_idx - first_row) else {
                continue;
            };
            if rv.row != row_idx {
                continue;
            }
            let hints = inlay_by_line
                .get(&rv.line)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let lenses = code_lens_by_line
                .get(&rv.line)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let dcol = segment_disp(rv, pos.col)
                + inlay_shift_before(hints, rv.start_col, pos.col)
                + code_lens_shift(lenses, rv);
            let x = gutter_w + TEXT_PAD + dcol as f32 * char_w - scroll_x;
            let y = row_idx as f32 * LINE_H - scroll_y;
            let extra_id = if group == 0 {
                format!("editor-cursor-extra-{extra_idx}")
            } else {
                format!("editor-cursor-extra-{extra_idx}-g{group}")
            };
            layers.push(
                div()
                    .id(extra_id)
                    .class(if smooth_caret {
                        "cursor cursor-extra smooth"
                    } else {
                        "cursor cursor-extra"
                    })
                    .left(px(x))
                    .top(px(y))
                    .h(px(LINE_H - 2.0))
                    .w(px(2.0)),
            );
        }

        // gutter (fixed horizontally, scrolls vertically with the text)
        let mut gutter = div()
            .class("gutter")
            .w(px(gutter_w))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    this.with_cursor_history(|this| {
                        this.refresh_active_wrap();
                        let rel_y = e.position.y.0 - this.geom.vp_y;
                        let scroll_y = this.docs.get(idx).map(|o| o.scroll_y).unwrap_or(0.0);
                        let row_count = this.docs[idx]
                            .wrap
                            .as_ref()
                            .map(|w| w.row_count())
                            .unwrap_or_else(|| this.docs[idx].doc.line_count())
                            .max(1);
                        let row = ((rel_y + scroll_y) / LINE_H).floor().max(0.0) as usize;
                        let row = row.min(row_count.saturating_sub(1));
                        let line = if let Some(w) = &this.docs[idx].wrap {
                            w.row(row).map(|r| r.line).unwrap_or(row)
                        } else {
                            row
                        };
                        let rel_x = e.position.x.0 - this.geom.vp_x;
                        if rel_x < 18.0 {
                            let is_active = idx == this.active.unwrap_or(idx);
                            if is_active && this.foldable_at_line(line) {
                                this.toggle_fold_at(line);
                            } else {
                                this.debug_toggle_breakpoint_for_line(idx, line, cx);
                            }
                            cx.stop_propagation();
                            cx.notify();
                            return;
                        }
                        if let Some(open) = this.docs.get_mut(idx) {
                            open.doc.select_line_at(line);
                        }
                        this.focus = FocusArea::Editor;
                        cx.stop_propagation();
                        cx.notify();
                    });
                }),
            );
        for n in numbers {
            gutter = gutter.child(n);
        }

        // vertical scrollbar
        let content_h = row_count as f32 * LINE_H;
        let scroll_max_y = super::editor_max_scroll_y(row_count, vp_h, scroll_beyond);
        let mut scrollbar = div().class("scrollbar-track").on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, e: &MouseDownEvent, _, cx| {
                this.refresh_active_wrap();
                let rel_y = (e.position.y.0 - this.geom.vp_y).clamp(0.0, this.geom.vp_h);
                let frac = if this.geom.vp_h > 1.0 {
                    rel_y / this.geom.vp_h
                } else {
                    0.0
                };
                let row_count = this.active_row_count();
                let scroll_beyond = this
                    .active
                    .map(|i| this.doc_scroll_beyond_last_line(i))
                    .unwrap_or(this.settings.scroll_beyond_last_line);
                let max_y = super::editor_max_scroll_y(row_count, this.geom.vp_h, scroll_beyond);
                if let Some(open) = this.active_doc_mut() {
                    open.scroll_y = frac * max_y;
                }
                this.focus = FocusArea::Editor;
                cx.stop_propagation();
                cx.notify();
            }),
        );
        if scroll_max_y > 0.0 {
            let thumb_h = (vp_h * vp_h / content_h.max(vp_h)).clamp(24.0, vp_h);
            let travel = (vp_h - thumb_h).max(0.0);
            let frac = (scroll_y / scroll_max_y.max(1.0)).clamp(0.0, 1.0);
            let thumb_top = frac * travel;
            scrollbar = scrollbar.child(
                div()
                    .class("scrollbar-thumb")
                    .top(px(thumb_top))
                    .h(px(thumb_h)),
            );
        }

        let viewport_id = group_scoped_id("editor-viewport", group);
        let mut viewport = div()
            .id(viewport_id)
            .class("editor-viewport")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    this.with_cursor_history(|this| {
                        if this.split.is_some() {
                            this.focus_editor_group(group);
                        }
                        this.focus = FocusArea::Editor;
                        this.lsp_pointer_activity();
                        this.completion = None;
                        this.hover = None;
                        this.signature_help = None;
                        this.signature_help_pending = false;
                        if let Some(pos) =
                            this.position_from_point(e.position.x.0, e.position.y.0)
                        {
                            if e.modifiers.control && this.open_document_link_at(pos) {
                                this.dragging = false;
                                cx.stop_propagation();
                                cx.notify();
                                return;
                            }
                            if e.modifiers.alt {
                                this.add_extra_cursor_at(pos);
                                this.dragging = false;
                                cx.notify();
                                return;
                            }
                            if let Some(open) = this.active_doc_mut() {
                                open.clear_multi_cursors();
                                if e.click_count >= 3 {
                                    open.doc.select_line_at(pos.line);
                                } else if e.click_count == 2 {
                                    open.doc.select_word_at(pos);
                                } else if e.modifiers.shift {
                                    open.doc.set_cursor(pos, true);
                                } else {
                                    open.doc.set_cursor(pos, false);
                                }
                            }
                            this.dragging = true;
                        }
                        this.ensure_cursor_visible();
                        cx.notify();
                    });
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, window, cx| {
                if e.pressed_button != Some(MouseButton::Left) {
                    if this.dragging {
                        this.dragging = false;
                        cx.notify();
                    }
                    this.lsp_mouse_hover_move(e.position.x.0, e.position.y.0, cx);
                    return;
                }
                if !this.dragging {
                    return;
                }
                // Capture only once a drag moves: capturing on mouse-down retargets
                // the subsequent click to the viewport and breaks child click
                // handlers such as code lenses and breakpoints.
                window.set_pointer_capture(cx);
                if let Some(pos) = this.position_from_point(e.position.x.0, e.position.y.0) {
                    this.with_cursor_history(|this| {
                        if let Some(open) = this.active_doc_mut() {
                            let anchor = open.doc.selection.anchor;
                            open.doc.set_selection(anchor, pos);
                        }
                        this.ensure_cursor_visible();
                    });
                    cx.notify();
                }
            }))
            .on_mouse_leave(cx.listener(|this, _, _, cx| {
                this.lsp_mouse_hover_leave(cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.dragging {
                        this.dragging = false;
                        cx.notify();
                    }
                }),
            )
            .on_context_menu(cx.listener(move |this, e: &ContextMenuEvent, _, cx| {
                cx.stop_propagation();
                if this.split.is_some() {
                    this.focus_editor_group(group);
                }
                this.focus = FocusArea::Editor;
                this.context_menu = Some(super::ContextMenuState {
                    x: e.position.x.0,
                    y: e.position.y.0,
                    target: super::ContextMenuTarget::Editor,
                    submenus: Vec::new(),
                });
                cx.notify();
            }))
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, cx| {
                this.lsp_pointer_activity();
                if e.modifiers.shift {
                    this.scroll_editor(0.0, e.delta);
                } else {
                    this.scroll_editor(e.delta, 0.0);
                }
                cx.stop_propagation();
                cx.notify();
            }));

        viewport = viewport
            .child(
                span()
                    .id(group_scoped_id("charprobe", group))
                    .class("code probe")
                    .child("0000000000"),
            )
            .child(gutter)
            .child(scrollbar);
        for layer in layers {
            viewport = viewport.child(layer);
        }
        if !sticky_headers.is_empty() {
            let sticky_id = group_scoped_id("sticky-scroll", group);
            let mut sticky = div()
                .id(sticky_id)
                .class("sticky-scroll")
                .h(px(sticky_headers.len() as f32 * LINE_H));
            for (i, header) in sticky_headers.iter().enumerate() {
                let row_id = if group == 0 {
                    format!("sticky-line-{i}")
                } else {
                    format!("sticky-line-{i}-g{group}")
                };
                let header_line = header.line;
                sticky = sticky.child(
                    div()
                        .id(row_id)
                        .class("sticky-row")
                        .top(px(i as f32 * LINE_H))
                        .pl(px(gutter_w + TEXT_PAD))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                this.refresh_active_wrap();
                                let row = this
                                    .docs
                                    .get(idx)
                                    .and_then(|o| {
                                        o.wrap
                                            .as_ref()
                                            .map(|w| w.row_for_line_start(header_line))
                                    })
                                    .unwrap_or(header_line);
                                if let Some(open) = this.docs.get_mut(idx) {
                                    open.scroll_y = row as f32 * LINE_H;
                                }
                                this.clamp_scroll();
                                this.focus = FocusArea::Editor;
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                        .child(span().class("sticky-label").child(header.label.clone()))
                        .child(
                            span()
                                .class("sticky-range")
                                .child(format!(":{}", header.line + 1)),
                        ),
                );
            }
            viewport = viewport.child(sticky);
        }
        // Put the wrap layout and provider indexes back after the frame's
        // layer building.
        self.docs[idx].wrap = wrap;
        self.docs[idx].semantic_tokens_by_line = semantic_by_line_owned;
        self.docs[idx].inlay_hints_by_line = inlay_by_line_owned;
        self.docs[idx].code_lenses_by_line = code_lens_by_line_owned;
        self.docs[idx].doc_highlights = doc_highlights;
        self.docs[idx].doc_links = doc_links;
        self.docs[idx].color_infos = color_infos;
        if self.doc_bool_setting(idx, "editor.minimap.enabled", self.settings.minimap)
            && self.doc_minimap_size(idx) != MinimapSize::None
        {
            let minimap = self.render_minimap(idx, group, cx);
            viewport = viewport.child(minimap);
        }

        if find_open && focused {
            let mut input = div()
                .id("find-input")
                .class(if find_focus && !find_replace_focus {
                    "find-input focus"
                } else {
                    "find-input"
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.focus = FocusArea::Find;
                        this.find.focus_replace = false;
                        cx.stop_propagation();
                        cx.notify();
                    }),
                );
            if find_query.is_empty() {
                input = input.child(span().class("placeholder").child("Find"));
            } else {
                input = input.child(find_query.clone());
            }
            let count_text = if find_query.is_empty() {
                String::new()
            } else if find_count == 0 {
                "No results".to_string()
            } else {
                format!("{} of {}", find_current + 1, find_count)
            };
            let case_class = if find_case {
                "find-toggle on"
            } else {
                "find-toggle"
            };
            let word_class = if find_whole_word {
                "find-toggle on"
            } else {
                "find-toggle"
            };
            let regex_class = if find_regex {
                "find-toggle on"
            } else {
                "find-toggle"
            };
            let selection_class = if find_in_selection {
                "find-toggle on"
            } else {
                "find-toggle"
            };
            let preserve_case_class = if find_preserve_case {
                "find-toggle on"
            } else {
                "find-toggle"
            };
            let replace_toggle_class = if find_replace_open {
                "find-toggle text-toggle on"
            } else {
                "find-toggle text-toggle"
            };
            let mut widget = div()
                .class("find-widget")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.focus = FocusArea::Find;
                        cx.stop_propagation();
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .class("find-row")
                        .child(input)
                        .child(span().class("find-count").child(count_text))
                        .child(
                            div()
                                .id("find-toggle-replace")
                                .class(replace_toggle_class)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.find.replace_open = !this.find.replace_open;
                                        if !this.find.replace_open {
                                            this.find.focus_replace = false;
                                        } else {
                                            this.find.focus_replace = true;
                                        }
                                        cx.notify();
                                    }),
                                )
                                .child("Replace"),
                        )
                        .child(
                            div()
                                .id("find-toggle-case")
                                .class(case_class)
                                .title("Match Case")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_find_case();
                                        cx.notify();
                                    }),
                                )
                                .child("Aa"),
                        )
                        .child(
                            div()
                                .id("find-toggle-word")
                                .class(word_class)
                                .title("Match Whole Word")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_find_whole_word();
                                        cx.notify();
                                    }),
                                )
                                .child("ab"),
                        )
                        .child(
                            div()
                                .id("find-toggle-regex")
                                .class(regex_class)
                                .title("Use Regular Expression")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_find_regex();
                                        cx.notify();
                                    }),
                                )
                                .child(".*"),
                        )
                        .child(
                            div()
                                .id("find-toggle-selection")
                                .class(selection_class)
                                .title("Find in Selection")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_find_in_selection();
                                        cx.notify();
                                    }),
                                )
                                .child("Sel"),
                        )
                        .child(
                            div()
                                .id("find-toggle-preserve-case")
                                .class(preserve_case_class)
                                .title("Preserve Case")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_find_preserve_case();
                                        cx.notify();
                                    }),
                                )
                                .child("AB"),
                        )
                        .child(
                            div()
                                .class("find-btn")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.with_cursor_history(|this| this.find_step(-1));
                                        cx.notify();
                                    }),
                                )
                                .child(icons::icon(icons::CHEVRON_UP)),
                        )
                        .child(
                            div()
                                .class("find-btn")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.with_cursor_history(|this| this.find_step(1));
                                        cx.notify();
                                    }),
                                )
                                .child(icons::icon(icons::CHEVRON_DOWN)),
                        )
                        .child(
                            div()
                                .class("find-btn")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.find.open = false;
                                        this.find.focus_replace = false;
                                        this.focus = FocusArea::Editor;
                                        cx.notify();
                                    }),
                                )
                                .child(icons::icon(icons::CLOSE)),
                        ),
                );
            if find_replace_open {
                let mut replace_input = div()
                    .id("find-replace-input")
                    .class(if find_replace_focus {
                        "find-input focus"
                    } else {
                        "find-input"
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.focus = FocusArea::Find;
                            this.find.focus_replace = true;
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    );
                if find_replace.is_empty() {
                    replace_input =
                        replace_input.child(span().class("placeholder").child("Replace"));
                } else {
                    replace_input = replace_input.child(find_replace.clone());
                }
                widget = widget.child(
                    div()
                        .class("find-row")
                        .child(replace_input)
                        .child(
                            div()
                                .id("find-replace")
                                .class("find-btn wide")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.with_cursor_history(|this| this.replace_current());
                                        cx.notify();
                                    }),
                                )
                                .child("Replace"),
                        )
                        .child(
                            div()
                                .id("find-replace-all")
                                .class("find-btn wide")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.with_cursor_history(|this| this.replace_all());
                                        cx.notify();
                                    }),
                                )
                                .child("All"),
                        ),
                );
            }
            viewport = viewport.child(widget);
        }
        if focused {
            if let Some(popup) = self.render_completion_popup(cx) {
                viewport = viewport.child(popup);
            }
            if let Some(popup) = self.render_signature_popup(cx) {
                viewport = viewport.child(popup);
            }
            if let Some(popup) = self.render_hover_popup(cx) {
                viewport = viewport.child(popup);
            }
        }

        viewport
    }

    fn render_minimap(&mut self, idx: usize, group: usize, cx: &mut Context<Self>) -> Div {
        let size_mode = self.doc_minimap_size(idx);
        let full_rows = ((self.geom.vp_h / 3.0).floor() as usize).max(1);
        let line_count_all = self.docs[idx].doc.line_count().max(1);
        let rows = match size_mode {
            MinimapSize::Proportional => line_count_all.min(full_rows).max(1),
            _ => full_rows,
        };
        let render_characters = self.doc_bool_setting(
            idx,
            "editor.minimap.renderCharacters",
            self.settings.minimap_render_characters,
        );
        let version = self.docs[idx].doc.version;
        let cached = self.docs[idx]
            .minimap
            .as_ref()
            .is_some_and(|c| {
                c.version == version && c.rows == rows && c.render_characters == render_characters
            });
        let bars: Rc<Vec<super::MinimapBar>> = if cached {
            self.docs[idx].minimap.as_ref().unwrap().bars.clone()
        } else {
            let line_count = self.docs[idx].doc.line_count();
            let lang = self.docs[idx].doc.language;
            let mut bars: Vec<super::MinimapBar> = Vec::with_capacity(rows);
            if line_count > 0 {
                for r in 0..rows {
                    let li = r * line_count / rows;
                    if li >= line_count {
                        continue;
                    }
                    let text = self.docs[idx].doc.line(li);
                    if text.trim().is_empty() {
                        continue;
                    }
                    if render_characters {
                        minimap_line_bars(&text, lang, r, &mut bars);
                    } else {
                        minimap_block_bars(&text, r, &mut bars);
                    }
                }
            }
            let bars = Rc::new(bars);
            self.docs[idx].minimap = Some(super::MinimapCache {
                version,
                rows,
                render_characters,
                bars: bars.clone(),
            });
            bars
        };
        let colors = minimap_colors(&self.active_color_theme);
        // Minimap decorations: selection bands, diagnostic markers, and find
        // matches. All are bounded so a pathological file cannot bloat a frame.
        let selection_color = self
            .active_color_theme
            .vars
            .get("selection")
            .and_then(|s| parse_color(s))
            .unwrap_or_else(|| match self.active_color_theme.kind {
                Theme::Light => rgb(0xadd6ff),
                _ => rgb(0x264f78),
            })
            .opacity(0.55);
        let mut selection_bands: Vec<(usize, usize)> = Vec::new();
        {
            let doc = &self.docs[idx].doc;
            let (s, e) = doc.selection.normalized();
            selection_bands.push((s.line, e.line));
            for sel in self.docs[idx].extra_selections.iter().take(32) {
                let (s, e) = sel.normalized();
                selection_bands.push((s.line, e.line));
            }
        }
        let error_color = self
            .active_color_theme
            .vars
            .get("error")
            .and_then(|s| parse_color(s))
            .unwrap_or_else(|| rgb(0xf14c4c));
        let warning_color = self
            .active_color_theme
            .vars
            .get("warning")
            .and_then(|s| parse_color(s))
            .unwrap_or_else(|| rgb(0xcca700));
        let info_color = self
            .active_color_theme
            .vars
            .get("info")
            .and_then(|s| parse_color(s))
            .unwrap_or_else(|| rgb(0x3794ff));
        let mut markers: Vec<(usize, Rgba)> = Vec::new();
        if let Some(path) = self.docs[idx].doc.path.clone() {
            for d in self.diagnostics_for(&path).iter().take(256) {
                let color = match d.severity_code() {
                    1 => error_color,
                    2 => warning_color,
                    3 => info_color,
                    _ => rgb(0x9d9d9d),
                };
                markers.push((d.range.start.line as usize, color));
            }
        }
        let find_color = self
            .active_color_theme
            .vars
            .get("find-match")
            .and_then(|s| parse_color(s))
            .unwrap_or_else(|| rgb(0xea5c00))
            .opacity(0.9);
        if self.active == Some(idx) && !self.find.query.is_empty() {
            for m in self.find_matches_for(idx).iter().take(256) {
                markers.push((m.start.line, find_color));
            }
        }
        let scale_y = (rows as f32 * 3.0) / line_count_all as f32;
        let show_slider = self.settings.minimap_show_slider;
        let scroll_y = self.docs[idx].scroll_y;
        let vp_h = self.geom.vp_h.max(1.0);
        let row_count = self.docs[idx].doc.line_count().max(1);
        let content_h = row_count as f32 * LINE_H;
        let scroll_beyond = self.doc_scroll_beyond_last_line(idx);
        let row_count_total = self.docs[idx]
            .wrap
            .as_ref()
            .map(|w| w.row_count())
            .unwrap_or_else(|| self.docs[idx].doc.line_count());
        let max_scroll_y = super::editor_max_scroll_y(row_count_total, vp_h, scroll_beyond);
        let frac = if max_scroll_y > 0.0 {
            (scroll_y / max_scroll_y).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let slider_h = (vp_h / content_h.max(vp_h) * vp_h).clamp(18.0, vp_h);
        let slider_top = frac * (vp_h - slider_h).max(0.0);
        let minimap_id = group_scoped_id("minimap", group);
        let mut minimap = div()
            .id(minimap_id)
            .class("minimap")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    if this.split.is_some() {
                        this.focus_editor_group(group);
                    }
                    let rel_y = (e.position.y.0 - this.geom.vp_y).clamp(0.0, this.geom.vp_h.max(1.0));
                    let vp_h = this.geom.vp_h.max(1.0);
                    let frac = rel_y / vp_h;
                    this.refresh_active_wrap();
                    let row_count = this.docs.get(idx).map(|o| o.doc.line_count()).unwrap_or(0);
                    let scroll_beyond = this
                        .docs
                        .get(idx)
                        .map(|_| this.doc_scroll_beyond_last_line(idx))
                        .unwrap_or(false);
                    let rows = this
                        .docs
                        .get(idx)
                        .and_then(|o| o.wrap.as_ref().map(|w| w.row_count()))
                        .unwrap_or(row_count);
                    let max_y = super::editor_max_scroll_y(rows, vp_h, scroll_beyond);
                    // Clicking the minimap centers the clicked line in the
                    // viewport (VS Code behavior); dragging then keeps the
                    // pointer anchored to the same content offset.
                    let line = ((frac * row_count as f32).floor() as usize)
                        .min(row_count.saturating_sub(1));
                    let row = this
                        .docs
                        .get(idx)
                        .and_then(|o| o.wrap.as_ref().map(|w| w.row_for_line_start(line)))
                        .unwrap_or(line);
                    let target = (row as f32 * LINE_H - (vp_h - LINE_H) * 0.5)
                        .clamp(0.0, max_y);
                    if let Some(open) = this.docs.get_mut(idx) {
                        open.scroll_y = target;
                    }
                    this.minimap_drag = Some(idx);
                    this.minimap_drag_offset = target - frac * max_y;
                    window.set_pointer_capture(cx);
                    this.focus = FocusArea::Editor;
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, _, cx| {
                if this.minimap_drag != Some(idx)
                    || e.pressed_button != Some(MouseButton::Left)
                {
                    return;
                }
                let rel_y = (e.position.y.0 - this.geom.vp_y)
                    .clamp(0.0, this.geom.vp_h.max(1.0));
                let frac = rel_y / this.geom.vp_h.max(1.0);
                let vp_h = this.geom.vp_h.max(1.0);
                let scroll_beyond = this.doc_scroll_beyond_last_line(idx);
                let rows = this.docs[idx]
                    .wrap
                    .as_ref()
                    .map(|w| w.row_count())
                    .unwrap_or_else(|| this.docs[idx].doc.line_count());
                let max_y = super::editor_max_scroll_y(rows, vp_h, scroll_beyond);
                if let Some(open) = this.docs.get_mut(idx) {
                    open.scroll_y =
                        (frac * max_y + this.minimap_drag_offset).clamp(0.0, max_y);
                }
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    if this.minimap_drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            // Paint every bar on one canvas instead of building hundreds of
            // absolutely-positioned divs every frame.
            .child(canvas(move |bounds, painter| {
                let x = bounds.origin.x + 2.0;
                let oy = bounds.origin.y;
                let max_x = bounds.origin.x + bounds.size.width - 2.0;
                for &(start_line, end_line) in &selection_bands {
                    let y0 = oy + start_line as f32 * scale_y;
                    let y1 = oy + (end_line + 1) as f32 * scale_y;
                    painter.fill(
                        Bounds {
                            origin: point(bounds.origin.x, y0),
                            size: size(bounds.size.width, (y1 - y0).max(2.0)),
                        },
                        selection_color,
                    );
                }
                for bar in bars.iter() {
                    let bx = (x + bar.x).min(max_x);
                    let width = bar.width.min((max_x - bx).max(1.0));
                    painter.fill(
                        Bounds {
                            origin: point(bx, oy + bar.row as f32 * 3.0),
                            size: size(width, 2.0),
                        },
                        colors[bar.kind.min(5) as usize],
                    );
                }
                for &(line, color) in &markers {
                    let my = (oy + line as f32 * scale_y).min(oy + bounds.size.height - 3.0);
                    painter.fill(
                        Bounds {
                            origin: point(max_x - 4.0, my),
                            size: size(4.0, 3.0),
                        },
                        color,
                    );
                }
            }).class("minimap-canvas"))
            .child(
                div()
                    .id(group_scoped_id("minimap-slider", group))
                    .class(match show_slider {
                        MinimapShowSlider::Always => "minimap-slider show",
                        MinimapShowSlider::MouseOver => "minimap-slider mouseover",
                        MinimapShowSlider::Never => "minimap-slider never",
                    })
                    .top(px(slider_top))
                    .h(px(slider_h)),
            );
        let _ = &mut minimap;
        minimap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leading_indent_display_handles_spaces_tabs_and_scan_limit() {
        assert_eq!(leading_indent_display("", 100), 0);
        assert_eq!(leading_indent_display("foo", 100), 0);
        assert_eq!(leading_indent_display("    foo", 100), 4);
        assert_eq!(leading_indent_display("\tfoo", 100), 4);
        assert_eq!(leading_indent_display("  \tfoo", 100), 4);
        assert_eq!(leading_indent_display("\t\tfoo", 100), 8);
        assert_eq!(leading_indent_display("        ", 6), 6);
        assert_eq!(leading_indent_display("  \tfoo", 2), 4);
    }

    #[test]
    fn active_indent_guide_col_uses_deepest_leading_stop() {
        assert_eq!(active_indent_guide_col(0), None);
        assert_eq!(active_indent_guide_col(2), Some(0));
        assert_eq!(active_indent_guide_col(4), Some(0));
        assert_eq!(active_indent_guide_col(8), Some(4));
        assert_eq!(active_indent_guide_col(12), Some(8));
    }

    #[test]
    fn minimap_block_bars_mark_non_empty_lines() {
        let mut bars = Vec::new();
        minimap_block_bars("    let x = 1;", 3, &mut bars);
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].row, 3);
        assert!(bars[0].x > 0.0);
        assert!(bars[0].width > 1.0);
        let mut empty = Vec::new();
        minimap_block_bars("   \t", 0, &mut empty);
        assert!(empty.is_empty());
    }

    #[test]
    fn sticky_headers_follow_nested_scopes_and_reject_continuations() {
        let doc = TextDocument::from_text(
            None,
            "mod outer {\n    fn inner() {\n        let x = 1;\n    }\n}\n",
        );
        let headers = sticky_headers_for(&doc, 2, 8, 5);
        let lines: Vec<usize> = headers.iter().map(|h| h.line).collect();
        assert_eq!(lines, vec![0, 1]);
        assert!(headers[0].label.starts_with("mod outer"));
        assert!(headers[1].label.starts_with("fn inner"));
        let capped = sticky_headers_for(&doc, 2, 8, 1);
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].line, 1);

        // Continuation lines (`let x =`) are not scope headers, and an anchor
        // at top level has no enclosing scopes.
        let doc = TextDocument::from_text(None, "let x =\n    foo();\n    bar();\n");
        assert!(sticky_headers_for(&doc, 1, 4, 5).is_empty());
        assert!(sticky_headers_for(&doc, 0, 0, 5).is_empty());
        assert_eq!(sticky_label("  fn   foo() {  "), "fn foo() {");
    }

    #[test]
    fn bracket_analysis_collects_colors_and_cross_line_pairs() {
        let doc = TextDocument::from_text(None, "fn main() {\n    if x {\n    }\n}\n");
        let info = analyze_brackets(&doc, 0, 3, true, true);
        assert_eq!(info.pairs.len(), 2, "expected outer and inner brace pairs");
        let inner = info
            .pairs
            .iter()
            .find(|p| p.open_line == 1)
            .expect("inner pair");
        assert_eq!((inner.open_line, inner.close_line), (1, 2));
        assert_eq!(inner.color, 1);
        let outer = info
            .pairs
            .iter()
            .find(|p| p.open_line == 0)
            .expect("outer pair");
        assert_eq!((outer.open_line, outer.close_line), (0, 3));
        assert_eq!(outer.color, 0);

        // Same-line pairs get colors but never a guide.
        let line0 = info.colors.get(&0).expect("line 0 bracket colors");
        assert!(line0.len() >= 3, "paren pair and opening brace colored");
        for pair in &info.pairs {
            assert!(pair.open_line < pair.close_line);
        }
        // Closing braces take the color of their matching opener.
        assert!(info.colors[&2].iter().any(|&(_, c)| c == 1));
        assert!(info.colors[&3].iter().any(|&(_, c)| c == 0));

        // Bounded line window: a pair whose lines are far from the viewport
        // contributes no guides, and no colors when disabled.
        let doc = TextDocument::from_text(None, "{\n}\n");
        let colors_only = analyze_brackets(&doc, 0, 1, true, false);
        assert!(colors_only.pairs.is_empty());
        assert_eq!(colors_only.colors.len(), 2);
        let guides_only = analyze_brackets(&doc, 0, 1, false, true);
        assert!(guides_only.colors.is_empty());
        assert_eq!(guides_only.pairs.len(), 1);
        let none = analyze_brackets(&doc, 0, 1, false, false);
        assert!(none.colors.is_empty() && none.pairs.is_empty());
    }

    #[test]
    fn whitespace_marker_visibility_follows_vscode_modes() {
        let text = "foo  bar \tbaz ";
        let pos = |needle: &str| text.find(needle).unwrap();
        let single = pos(" bar");
        let double = pos("  bar");
        let turbo = pos("\tbaz");
        let leading = "  x";
        let trailing_space = text.len() - 1;
        let selection = vec![(double, double + 2)];

        for (ch, byte) in [
            (' ', single),
            (' ', double),
            (' ', double + 1),
            (' ', trailing_space),
            ('\t', turbo),
        ] {
            assert!(!whitespace_marker_visible(
                ch,
                text,
                byte,
                RenderWhitespace::None,
                0,
                &selection
            ));
            assert!(whitespace_marker_visible(
                ch,
                text,
                byte,
                RenderWhitespace::All,
                0,
                &selection
            ));
        }
        assert!(!whitespace_marker_visible(
            'a',
            text,
            0,
            RenderWhitespace::All,
            0,
            &selection
        ));

        // Trailing: only the final whitespace run.
        let trailing_start = text.len() - 1;
        assert!(!whitespace_marker_visible(
            ' ',
            text,
            single,
            RenderWhitespace::Trailing,
            trailing_start,
            &[]
        ));
        assert!(!whitespace_marker_visible(
            '\t',
            text,
            turbo,
            RenderWhitespace::Trailing,
            trailing_start,
            &[]
        ));
        assert!(whitespace_marker_visible(
            ' ',
            text,
            trailing_space,
            RenderWhitespace::Trailing,
            trailing_start,
            &[]
        ));

        // Boundary: hides a single space between non-whitespace chars, but
        // renders runs, tabs, edge whitespace, and indentation.
        assert!(!whitespace_marker_visible(
            ' ',
            "foo bar",
            3,
            RenderWhitespace::Boundary,
            0,
            &[]
        ));
        assert!(whitespace_marker_visible(
            ' ',
            text,
            double,
            RenderWhitespace::Boundary,
            0,
            &[]
        ));
        assert!(whitespace_marker_visible(
            ' ',
            text,
            double + 1,
            RenderWhitespace::Boundary,
            0,
            &[]
        ));
        assert!(whitespace_marker_visible(
            '\t',
            text,
            turbo,
            RenderWhitespace::Boundary,
            0,
            &[]
        ));
        assert!(whitespace_marker_visible(
            ' ',
            text,
            trailing_space,
            RenderWhitespace::Boundary,
            0,
            &[]
        ));
        assert!(whitespace_marker_visible(
            ' ',
            leading,
            0,
            RenderWhitespace::Boundary,
            0,
            &[]
        ));
        assert!(whitespace_marker_visible(
            ' ',
            leading,
            1,
            RenderWhitespace::Boundary,
            0,
            &[]
        ));
        assert!(!whitespace_marker_visible(
            ' ',
            "a b",
            1,
            RenderWhitespace::Boundary,
            0,
            &[]
        ));

        // Selection: only whitespace inside the selection byte ranges.
        assert!(whitespace_marker_visible(
            ' ',
            text,
            double,
            RenderWhitespace::Selection,
            0,
            &selection
        ));
        assert!(whitespace_marker_visible(
            ' ',
            text,
            double + 1,
            RenderWhitespace::Selection,
            0,
            &selection
        ));
        assert!(!whitespace_marker_visible(
            ' ',
            text,
            text.find(" \t").unwrap(),
            RenderWhitespace::Selection,
            0,
            &selection
        ));
        assert!(!whitespace_marker_visible(
            '\t',
            text,
            turbo,
            RenderWhitespace::Selection,
            0,
            &selection
        ));
    }

    #[test]
    fn ws_row_precomputes_trailing_and_selection_ranges() {
        let row = |text: &str, start_col: usize, end_col: usize| RowView {
            row: 0,
            line: 0,
            start_col,
            end_col,
            first_seg: start_col == 0,
            foldable: false,
            folded: false,
            line_len: text.chars().count(),
            text: Rc::new(text.to_string()),
        };

        let line = row("abc  \t", 0, 6);
        let ws = WsRow::for_row(&line, None, &[], RenderWhitespace::Trailing);
        assert!(ws.active());
        assert_eq!(ws.trailing_start, 3);
        assert!(!ws.marks(&line.text, 2, 'c'));
        assert!(ws.marks(&line.text, 3, ' '));
        assert!(ws.marks(&line.text, 5, '\t'));

        // A wrapped segment that stops before the logical line end has no
        // trailing whitespace to render.
        let segment = row("abc  \t", 0, 2);
        let ws = WsRow::for_row(&segment, None, &[], RenderWhitespace::Trailing);
        assert_eq!(ws.trailing_start, usize::MAX);

        // Wrapped segment containing only the line's trailing whitespace.
        let tail = row("abc  ", 3, 5);
        let ws = WsRow::for_row(&tail, None, &[], RenderWhitespace::Trailing);
        assert_eq!(ws.trailing_start, 3);
        assert!(ws.marks(&tail.text, 3, ' '));
        assert!(ws.marks(&tail.text, 4, ' '));

        let line = row("foo  bar", 0, 8);
        let ws = WsRow::for_row(
            &line,
            Some((Position::new(0, 3), Position::new(0, 5))),
            &[(Position::new(0, 6), Position::new(0, 8))],
            RenderWhitespace::Selection,
        );
        assert_eq!(ws.selection, vec![(3, 5), (6, 8)]);
        assert!(ws.marks(&line.text, 3, ' '));
        assert!(ws.marks(&line.text, 4, ' '));
        assert!(!ws.marks(&line.text, 5, 'b'));
        assert!(!ws.marks(&line.text, 5, ' '));

        let ws = WsRow::for_row(
            &line,
            Some((Position::new(0, 0), Position::new(0, 0))),
            &[],
            RenderWhitespace::Selection,
        );
        assert!(ws.selection.is_empty());

        let ws = WsRow::for_row(&line, None, &[], RenderWhitespace::All);
        assert!(ws.selection.is_empty());
        assert!(ws.marks(&line.text, 3, ' '));
        let ws = WsRow::for_row(&line, None, &[], RenderWhitespace::None);
        assert!(!ws.active());
    }

    #[test]
    fn inlay_hint_shift_uses_padding_and_columns() {
        let hint = InlayHintSpan {
            line: 0,
            col: 2,
            label: ": i32".into(),
            kind: Some(1),
            padding_left: true,
            padding_right: false,
            tooltip: String::new(),
            text_edits: Vec::new(),
            command: None,
            data: None,
        };
        let hints = vec![hint];
        assert_eq!(inlay_shift_before(&hints, 0, 2), 0);
        assert_eq!(inlay_shift_before(&hints, 0, 3), 6);
        assert_eq!(inlay_shift_before(&hints, 3, 6), 0);
    }

    #[test]
    fn semantic_runs_override_syntax_tokens() {
        let syntax = vec![Token {
            start: 0,
            end: 12,
            kind: TokenKind::Keyword,
        }];
        let semantic = vec![SemanticTokenSpan {
            line: 0,
            start: 3,
            end: 8,
            kind: TokenKind::Function,
            modifiers: super::super::SEMANTIC_MODIFIER_DECLARATION
                | super::super::SEMANTIC_MODIFIER_DEPRECATED,
        }];
        let runs = build_line_runs(&syntax, &semantic, 0, 12, 0);
        assert_eq!(runs.len(), 3);
        assert_eq!((runs[0].start, runs[0].end), (0, 3));
        assert!(runs[0].sem.is_none());
        assert_eq!(runs[0].style, SpanStyle::class("tk-keyword"));
        assert_eq!((runs[1].start, runs[1].end), (3, 8));
        assert_eq!(runs[1].sem, Some(0));
        assert_eq!(
            runs[1].style,
            SpanStyle::class("tk-function").with_modifiers(
                super::super::SEMANTIC_MODIFIER_DECLARATION
                    | super::super::SEMANTIC_MODIFIER_DEPRECATED
            )
        );
        assert_eq!(
            runs[1].style.class_string(),
            "tk-function tk-sem-declaration tk-sem-deprecated"
        );
        assert_eq!((runs[2].start, runs[2].end), (8, 12));
        assert!(runs[2].sem.is_none());
        assert_eq!(runs[2].style, SpanStyle::class("tk-keyword"));
    }
}
