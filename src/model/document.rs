//! The text document: a rope-backed buffer, cursors, selections, edits,
//! undo/redo, find.
//!
//! Plain data with no UI dependency, so its tests run in milliseconds.
//! Columns are character indices within a line; byte offsets exist only inside
//! the rope, syntax tokens and file I/O. Lines are split on `\n`; joining them
//! with `\n` restores the exact text.
//!
//! Storage is a [`Rope`] (bounded chunks + prefix tables), so opening and
//! editing large files does not allocate one `String` per line, and undo/redo,
//! dirty tracking and saving avoid hashing or copying the whole buffer.

use std::borrow::Cow;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::SystemTime;

use regex::Regex;

use super::rope::Rope;
use super::snippet::{ActiveSnippet, apply_snippet_transform, parse_snippet};
use super::syntax::{
    AutoClosingPair, IndentAction, Language, LanguageConfiguration, SyntaxHighlighter, Token,
    TokenKind,
};

pub const TAB_WIDTH: usize = 4;
pub const INDENT: &str = "    ";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Position {
    pub line: usize,
    pub col: usize,
}

impl Position {
    pub const fn new(line: usize, col: usize) -> Self {
        Position { line, col }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Position,
    pub cursor: Position,
}

impl Selection {
    pub fn new(pos: Position) -> Self {
        Selection {
            anchor: pos,
            cursor: pos,
        }
    }

    pub fn between(anchor: Position, cursor: Position) -> Self {
        Selection { anchor, cursor }
    }

    pub fn normalized(&self) -> (Position, Position) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.cursor
    }

    pub fn range(&self) -> Option<(Position, Position)> {
        let (a, b) = self.normalized();
        (a != b).then_some((a, b))
    }
}

/// One selection's edits computed against the document before any multi-cursor
/// plans are applied, plus the selection that results from applying only those
/// edits. Multi-cursor commands compose these plans into one atomic undo step.
struct SelectionEditPlan {
    /// Disjoint replacements sorted left-to-right in pre-edit coordinates.
    edits: Vec<(Position, Position, String)>,
    /// Selection in the document after applying only `edits`.
    selection_after: Selection,
}

/// Map an original char offset through sorted, non-overlapping edits
/// `(start_offset, end_offset, inserted_char_len)`. Offsets inside a replaced
/// span clamp to the start of that replacement.
fn map_offset_through_edits(offset: usize, edits: &[(usize, usize, usize)]) -> usize {
    let mut delta: isize = 0;
    for &(start, end, new_len) in edits {
        if offset < start {
            break;
        }
        if offset >= end {
            delta += new_len as isize - (end - start) as isize;
        } else {
            return (start as isize + delta).max(0) as usize;
        }
    }
    (offset as isize + delta).max(0) as usize
}

fn plan_regions_overlap(
    a_start: Position,
    a_end: Position,
    b_start: Position,
    b_end: Position,
) -> bool {
    let a_point = a_start == a_end;
    let b_point = b_start == b_end;
    if a_point && b_point {
        return a_start == b_start;
    }
    if a_point {
        return b_start < a_start && a_start < b_end;
    }
    if b_point {
        return a_start < b_start && b_start < a_end;
    }
    a_start < b_end && b_start < a_end
}

fn plan_edits_overlap(a: &[(Position, Position, String)], b: &[(Position, Position, String)]) -> bool {
    a.iter().any(|(a_start, a_end, _)| {
        b.iter().any(|(b_start, b_end, _)| {
            plan_regions_overlap(*a_start, *a_end, *b_start, *b_end)
        })
    })
}

/// Merge overlapping single-range deletion plans into their union so multiple
/// cursors on one line (e.g. Delete All Left/Right) delete the whole covered
/// span instead of silently skipping the second cursor.
fn merge_overlapping_deletion_plans(plans: &mut [Option<SelectionEditPlan>]) {
    fn single_deletion(plan: &Option<SelectionEditPlan>) -> Option<(Position, Position)> {
        let plan = plan.as_ref()?;
        if plan.edits.len() != 1 || !plan.edits[0].2.is_empty() {
            return None;
        }
        let (start, end) = (plan.edits[0].0, plan.edits[0].1);
        (start < end).then_some((start, end))
    }
    loop {
        let mut merged_any = false;
        'outer: for i in 0..plans.len() {
            let Some((start_i, end_i)) = single_deletion(&plans[i]) else {
                continue;
            };
            for j in (i + 1)..plans.len() {
                let Some((start_j, end_j)) = single_deletion(&plans[j]) else {
                    continue;
                };
                if (start_i, end_i) == (start_j, end_j)
                    || !plan_regions_overlap(start_i, end_i, start_j, end_j)
                {
                    continue;
                }
                let start = start_i.min(start_j);
                let end = end_i.max(end_j);
                for index in [i, j] {
                    if let Some(plan) = plans[index].as_mut() {
                        plan.edits = vec![(start, end, String::new())];
                        plan.selection_after = Selection::new(start);
                    }
                }
                merged_any = true;
                break 'outer;
            }
        }
        if !merged_any {
            break;
        }
    }
}

/// A single buffer mutation, in order, for incremental consumers (LSP
/// `didChange`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentChange {
    pub start: Position,
    /// End of the replaced range in the document before this change.
    pub end: Position,
    /// UTF-16 columns (what LSP positions count) of start and end before the change.
    pub start_utf16: u32,
    pub end_utf16: u32,
    pub removed: String,
    pub inserted: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coalesce {
    None,
    Insert,
    Backspace,
    Delete,
}

#[derive(Clone, Debug)]
struct UndoEdit {
    start: Position,
    old_text: String,
    new_text: String,
}

#[derive(Clone, Debug)]
struct UndoEntry {
    /// Edits in application order. Undo applies their inverses in reverse;
    /// redo applies them forwards. Each start position is relative to the
    /// document state at the time that edit was applied.
    edits: Vec<UndoEdit>,
    before: Selection,
    after: Selection,
    coalesce: Coalesce,
    before_rev: u64,
    after_rev: u64,
}

/// Active linked-editing ranges. Offsets are character offsets in the
/// current buffer and index 0 is the reference range containing the cursor.
#[derive(Clone, Debug)]
struct LinkedEditState {
    ranges: Vec<(usize, usize)>,
    word_pattern: Option<Regex>,
}

#[derive(Clone, Debug)]
pub struct FindMatch {
    pub start: Position,
    pub end: Position,
}

/// Options for document find matching, mirroring the find widget's toggles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FindOptions {
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    /// Restrict matches to a range (Find in Selection).
    pub selection: Option<(Position, Position)>,
}

/// Apply VS Code style Preserve Case replacement: the matched text's casing
/// classification (all lower, all upper, or Title case) is projected onto the
/// replacement. Mixed-case inputs leave the replacement untouched.
pub fn preserve_case_replace(matched: &str, replacement: &str) -> String {
    let mut letters = matched.chars().filter(|c| c.is_alphabetic());
    let Some(first) = letters.next() else {
        return replacement.to_string();
    };
    let first_upper = first.is_uppercase();
    let first_lower = first.is_lowercase();
    let mut all_upper = first_upper;
    let mut all_lower = first_lower;
    let mut rest_lower = true;
    for ch in letters {
        if ch.is_uppercase() {
            all_lower = false;
            rest_lower = false;
        } else if ch.is_lowercase() {
            all_upper = false;
        } else {
            rest_lower = false;
        }
    }
    if all_upper {
        return replacement.to_uppercase();
    }
    if all_lower {
        return replacement.to_lowercase();
    }
    if first_upper && rest_lower {
        let mut chars = replacement.chars();
        if let Some(first) = chars.next() {
            return first
                .to_uppercase()
                .chain(chars)
                .collect::<String>();
        }
    }
    replacement.to_string()
}

#[inline]
pub(crate) fn is_word_boundary(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    !word(before) && !word(after)
}

#[inline]
pub(crate) fn is_word_boundary_bytes(text: &[u8], start: usize, end: usize) -> bool {
    let word = |b: Option<&u8>| {
        b.is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_')
    };
    !word(start.checked_sub(1).and_then(|i| text.get(i))) && !word(text.get(end))
}

/// Target case for `TextDocument::transform_case`, matching VS Code's
/// `editor.action.transformTo*` actions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseTransform {
    Upper,
    Lower,
    Title,
    Snake,
    Kebab,
    Camel,
    Pascal,
}

/// A motion of the cursor. `extend` keeps the selection anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Motion {
    Left,
    Right,
    Up,
    Down,
    WordLeft,
    WordRight,
    Home,
    End,
    DocStart,
    DocEnd,
    PageUp(usize),
    PageDown(usize),
}

#[derive(Clone, Debug)]
pub struct TextDocument {
    pub path: Option<PathBuf>,
    pub language: Language,
    pub selection: Selection,
    pub dirty: bool,
    pub version: u64,
    pub disk_mtime: Option<SystemTime>,
    rope: Rope,
    undo: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
    syntax: SyntaxHighlighter,
    goal_col: Option<usize>,
    /// Current buffer state id; undo entries restore earlier ids.
    revision: u64,
    saved_revision: u64,
    next_revision: u64,
    changes: Vec<DocumentChange>,
    /// Active snippet tab stops, if a snippet is currently being edited.
    snippet: Option<ActiveSnippet>,
    /// Active LSP linked-editing ranges mirrored while typing.
    linked_edit: Option<LinkedEditState>,
}

fn normalize_newlines_cow(text: &str) -> Cow<'_, str> {
    if text.as_bytes().contains(&b'\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

pub fn normalize_newlines(text: &str) -> String {
    normalize_newlines_cow(text).into_owned()
}

pub fn byte_of_col(line: &str, col: usize) -> usize {
    if line.is_ascii() {
        return col.min(line.len());
    }
    line.char_indices()
        .nth(col)
        .map(|(b, _)| b)
        .unwrap_or(line.len())
}

fn find_last_token_at_or_before(line: &str, token: &str, max_start_col: usize) -> Option<usize> {
    let token_len = token.chars().count();
    let line_len = line.chars().count();
    if token_len == 0 || line_len < token_len {
        return None;
    }
    let max_start = max_start_col.min(line_len - token_len);
    let prefix_end = byte_of_col(line, max_start + token_len);
    let idx = line[..prefix_end].rfind(token)?;
    Some(col_of_byte(line, idx))
}

fn find_first_token_from(line: &str, token: &str, from_col: usize) -> Option<usize> {
    if token.is_empty() {
        return None;
    }
    let line_len = line.chars().count();
    let from = from_col.min(line_len);
    let from_byte = byte_of_col(line, from);
    let rel = line[from_byte..].find(token)?;
    Some(col_of_byte(line, from_byte + rel))
}

fn shift_position_after_insert(pos: Position, at: Position, text: &str) -> Position {
    let newlines = memchr::memchr_iter(b'\n', text.as_bytes()).count();
    if newlines == 0 {
        let len = text.chars().count();
        if pos.line == at.line && pos.col >= at.col {
            return Position::new(pos.line, pos.col + len);
        }
        return pos;
    }
    if pos.line == at.line && pos.col > at.col {
        let last_len = text.rsplit('\n').next().unwrap_or("").chars().count();
        let delta = pos.col - at.col;
        return Position::new(at.line + newlines, last_len + delta);
    }
    if pos.line > at.line {
        return Position::new(pos.line + newlines, pos.col);
    }
    pos
}

/// Map a recorded selection position (in the document after later multi-cursor
/// plan edits) through an earlier replacement `[start, end) -> text` that is
/// applied later while composing plans bottom-up. Unlike the editor's
/// cursor-shift helper, a position at `start` stays before the replacement.
fn shift_recorded_position_through_edit(
    pos: &mut Position,
    start: Position,
    end: Position,
    text: &str,
) {
    if *pos < start {
        return;
    }
    if start == end {
        *pos = shift_position_after_insert(*pos, start, text);
        return;
    }
    let end_new = TextDocument::end_of_text(start, text);
    if *pos <= end {
        *pos = if *pos == end { end_new } else { start };
        return;
    }
    if pos.line == end.line {
        let delta = pos.col - end.col;
        *pos = Position::new(end_new.line, end_new.col + delta);
    } else {
        *pos = Position::new(end_new.line + (pos.line - end.line), pos.col);
    }
}

pub fn col_of_byte(line: &str, byte: usize) -> usize {
    let mut byte = byte.min(line.len());
    while byte > 0 && !line.is_char_boundary(byte) {
        byte -= 1;
    }
    if line.is_ascii() {
        return byte;
    }
    line[..byte].chars().count()
}

/// UTF-16 code units before character column `col` (LSP column units).
pub fn utf16_col(line: &str, col: usize) -> u32 {
    if line.is_ascii() {
        return col.min(line.len()) as u32;
    }
    line.chars().take(col).map(|c| c.len_utf16() as u32).sum()
}

/// Character column for a UTF-16 column (LSP -> editor columns).
pub fn char_col_from_utf16(line: &str, utf16: u32) -> usize {
    let mut units = 0u32;
    let mut chars = 0usize;
    for ch in line.chars() {
        if units >= utf16 {
            break;
        }
        units += ch.len_utf16() as u32;
        chars += 1;
    }
    chars
}

/// Display column of a character column, expanding tabs to the next tab stop.
pub fn display_col(line: &str, raw_col: usize) -> usize {
    if line.is_ascii() && !line.as_bytes().contains(&b'\t') {
        return raw_col.min(line.len());
    }
    let mut disp = 0;
    for (i, ch) in line.chars().enumerate() {
        if i >= raw_col {
            break;
        }
        if ch == '\t' {
            disp += TAB_WIDTH - (disp % TAB_WIDTH);
        } else {
            disp += 1;
        }
    }
    disp
}

/// Nearest character column for a target display column.
pub fn raw_col_for_display(line: &str, target_disp: usize) -> usize {
    if line.is_ascii() && !line.as_bytes().contains(&b'\t') {
        return target_disp.min(line.len());
    }
    let mut disp = 0;
    for (i, ch) in line.chars().enumerate() {
        let w = if ch == '\t' {
            TAB_WIDTH - (disp % TAB_WIDTH)
        } else {
            1
        };
        if target_disp < disp + w {
            // click in the right half of a wide tab snaps to the next stop
            return if ch == '\t' && target_disp >= disp + w / 2 {
                i + 1
            } else {
                i
            };
        }
        disp += w;
    }
    line.chars().count()
}

/// Expand tabs in `text` starting at display column `start_disp`.
pub fn expand_tabs(text: &str, start_disp: usize) -> String {
    expand_tabs_with_width(text, start_disp).0
}

/// Expand tabs and also return the display width of the result, avoiding a
/// second pass over the expanded text in hot rendering loops.
pub(crate) fn expand_tabs_with_width(text: &str, start_disp: usize) -> (String, usize) {
    if memchr::memchr(b'\t', text.as_bytes()).is_none() {
        let width = if text.is_ascii() {
            text.len()
        } else {
            text.chars().count()
        };
        return (text.to_string(), start_disp + width);
    }
    let mut out = String::with_capacity(text.len());
    let mut disp = start_disp;
    for ch in text.chars() {
        if ch == '\t' {
            let w = TAB_WIDTH - (disp % TAB_WIDTH);
            for _ in 0..w {
                out.push(' ');
            }
            disp += w;
        } else {
            out.push(ch);
            disp += 1;
        }
    }
    (out, disp)
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_word_char_with(c: char, pattern: Option<&Regex>) -> bool {
    match pattern {
        Some(re) => {
            let mut buf = [0u8; 4];
            re.is_match(c.encode_utf8(&mut buf))
        }
        None => is_word_char(c),
    }
}

fn single_char(text: &str) -> Option<char> {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => Some(ch),
        _ => None,
    }
}

static BUILTIN_AUTO_CLOSING_PAIRS: LazyLock<Vec<AutoClosingPair>> = LazyLock::new(|| {
    [
        ("(", ")"),
        ("[", "]"),
        ("{", "}"),
        ("\"", "\""),
        ("'", "'"),
        ("`", "`"),
    ]
    .into_iter()
    .map(|(open, close)| AutoClosingPair {
        open: open.to_string(),
        close: close.to_string(),
    })
    .collect()
});

fn builtin_auto_closing_pairs() -> &'static [AutoClosingPair] {
    &BUILTIN_AUTO_CLOSING_PAIRS
}

static BUILTIN_BRACKET_PAIRS: LazyLock<Vec<(String, String)>> = LazyLock::new(|| {
    [("(", ")"), ("[", "]"), ("{", "}")]
        .into_iter()
        .map(|(open, close)| (open.to_string(), close.to_string()))
        .collect()
});

fn builtin_bracket_pairs() -> &'static [(String, String)] {
    &BUILTIN_BRACKET_PAIRS
}

fn outdent_indent(leading: &str) -> String {
    if let Some(rest) = leading.strip_suffix('\t') {
        return rest.to_string();
    }
    let mut out = leading.to_string();
    let mut removed = 0usize;
    while removed < TAB_WIDTH && out.ends_with(' ') {
        out.pop();
        removed += 1;
    }
    out
}

/// Characters matched by JavaScript's `\s` plus the explicit `\uFEFF` and
/// `\u00A0` used by VS Code's Join Lines trailing-whitespace cleanup.
fn is_join_whitespace(ch: char) -> bool {
    ch == '\u{FEFF}' || ch.is_whitespace()
}

/// Replace a trailing whitespace run with a single space, matching VS Code's
/// `/[\s\uFEFF\xA0]+$/` cleanup before appending the next joined line.
fn collapse_trailing_whitespace_to_space(s: &mut String) {
    let cut = s
        .char_indices()
        .rev()
        .take_while(|(_, ch)| is_join_whitespace(*ch))
        .map(|(idx, _)| idx)
        .last()
        .unwrap_or(s.len());
    s.truncate(cut);
    s.push(' ');
}

/// VS Code sorts lines with the default locale collator: case-insensitive
/// primary order with lowercase before uppercase on ties for ASCII text.
fn compare_sort_lines(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.chars().flat_map(char::to_lowercase);
    let mut bi = b.chars().flat_map(char::to_lowercase);
    loop {
        match (ai.next(), bi.next()) {
            (Some(x), Some(y)) => match x.cmp(&y) {
                std::cmp::Ordering::Equal => {}
                other => return other,
            },
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, None) => break,
        }
    }
    b.cmp(a)
}

/// Default VS Code `editor.wordSeparators`.
const USUAL_WORD_SEPARATORS: &str = "`~!@#$%^&*()-=+[{]}\\|;:'\",.<>/?";

fn is_transform_word_char(ch: char) -> bool {
    !ch.is_whitespace() && !USUAL_WORD_SEPARATORS.contains(ch)
}

static TITLE_CASE_BOUNDARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)(^|[^\p{L}\p{N}']|((^|\P{L})'))\p{L}").expect("valid title regex")
});
static SNAKE_CASE_BOUNDARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\p{Ll})(\p{Lu})").expect("valid snake boundary regex"));
static SNAKE_SINGLE_LETTERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\p{Lu}|\p{N})(\p{Lu})(\p{Ll})").expect("valid snake single-letter regex")
});
static KEBAB_CASE_BOUNDARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\p{Ll})(\p{Lu})").expect("valid kebab boundary regex"));
static KEBAB_SINGLE_LETTERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(\p{Lu}|\p{N})(\p{Lu}\p{Ll})").expect("valid kebab single-letter regex")
});
static KEBAB_UNDERSCORE_BOUNDARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\S)(_)(\S)").expect("valid kebab underscore regex"));
static CAMEL_SINGLE_LINE_BOUNDARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[_\s-]+").expect("valid camel boundary regex"));
static CAMEL_MULTI_LINE_BOUNDARY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[_-]+").expect("valid camel multiline regex"));
static CAMEL_VALID_WORD_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^(\p{Lu}[^\p{Lu}])").expect("valid camel word start regex"));
static PASCAL_UPPER_CASE_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\p{Lu}+$").expect("valid pascal upper regex"));

fn transform_case_text(kind: CaseTransform, text: &str) -> String {
    match kind {
        CaseTransform::Upper => text.to_uppercase(),
        CaseTransform::Lower => text.to_lowercase(),
        CaseTransform::Title => {
            let lower = text.to_lowercase();
            TITLE_CASE_BOUNDARY
                .replace_all(&lower, |caps: &regex::Captures<'_>| {
                    caps[0].to_uppercase()
                })
                .into_owned()
        }
        CaseTransform::Snake => {
            let first = SNAKE_CASE_BOUNDARY.replace_all(text, "${1}_${2}");
            let second = SNAKE_SINGLE_LETTERS.replace_all(&first, "${1}_${2}${3}");
            second.to_lowercase()
        }
        CaseTransform::Kebab => {
            let first = KEBAB_UNDERSCORE_BOUNDARY.replace_all(text, "$1-$3");
            let second = KEBAB_CASE_BOUNDARY.replace_all(&first, "$1-$2");
            let third = KEBAB_SINGLE_LETTERS.replace_all(&second, "$1-$2");
            third.to_lowercase()
        }
        CaseTransform::Camel => {
            let boundary = if text.contains('\n') || text.contains('\r') {
                &*CAMEL_MULTI_LINE_BOUNDARY
            } else {
                &*CAMEL_SINGLE_LINE_BOUNDARY
            };
            let mut words = boundary.split(text);
            let first = words.next().unwrap_or("");
            let first = CAMEL_VALID_WORD_START
                .replace_all(first, |caps: &regex::Captures<'_>| {
                    caps[0].to_lowercase()
                })
                .into_owned();
            let mut out = first;
            for word in words {
                let mut chars = word.chars();
                if let Some(ch) = chars.next() {
                    out.extend(ch.to_uppercase());
                    out.push_str(chars.as_str());
                }
            }
            out
        }
        CaseTransform::Pascal => {
            let mut out = String::with_capacity(text.len());
            let push_word = |word: &str, out: &mut String| {
                let mut chars = word.chars();
                let Some(first) = chars.next() else {
                    return;
                };
                let rest = chars.as_str();
                let mut normalized = String::with_capacity(word.len() + 3);
                normalized.extend(first.to_uppercase());
                normalized.push_str(rest);
                if normalized.chars().count() > 1 && PASCAL_UPPER_CASE_WORD.is_match(&normalized)
                {
                    let mut chars = normalized.chars();
                    if let Some(ch) = chars.next() {
                        out.extend(ch.to_uppercase());
                        out.push_str(&chars.as_str().to_lowercase());
                    }
                } else {
                    out.push_str(&normalized);
                }
            };
            // Upstream splits at zero-width lookbehind after each '.', keeping
            // the period attached to the preceding segment.
            let mut segment_start = 0usize;
            for (idx, ch) in text.char_indices() {
                if ch == '.' {
                    let end = idx + ch.len_utf8();
                    for word in text[segment_start..end].split(|c| matches!(c, '_' | ' ' | '\t' | '-')) {
                        push_word(word, &mut out);
                    }
                    segment_start = end;
                }
            }
            if segment_start < text.len() {
                for word in text[segment_start..].split(|c| matches!(c, '_' | ' ' | '\t' | '-')) {
                    push_word(word, &mut out);
                }
            }
            out
        }
    }
}

fn trim_indent_chars(mut indent: String, count: usize) -> String {
    for _ in 0..count {
        if indent.ends_with(' ') || indent.ends_with('\t') {
            indent.pop();
        } else {
            break;
        }
    }
    indent
}

/// One line-level edit produced by Indent/Outdent Line. All edits start at
/// column 0, so they stay sorted when collected in ascending line order.
struct ShiftEdit {
    line: usize,
    end_col: usize,
    text: String,
}

/// Line-comment command mode matching VS Code's LineCommentCommand.Type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineCommentMode {
    Toggle,
    Add,
    Remove,
}

fn first_non_whitespace_index(line: &str) -> Option<usize> {
    line.chars().position(|ch| ch != ' ' && ch != '\t')
}

fn visible_column_from_column(line: &str, column_1based: usize, tab_size: usize) -> usize {
    let tab_size = tab_size.max(1);
    let mut visible = 0usize;
    for ch in line.chars().take(column_1based.saturating_sub(1)) {
        if ch == '\t' {
            visible += tab_size - (visible % tab_size);
        } else {
            visible += 1;
        }
    }
    visible
}

fn next_render_tab_stop(visible: usize, size: usize) -> usize {
    let size = size.max(1);
    visible + size - (visible % size)
}

fn prev_render_tab_stop(visible: usize, size: usize) -> usize {
    let size = size.max(1);
    if visible == 0 {
        0
    } else {
        ((visible - 1) / size) * size
    }
}

fn shifted_indent(
    line: &str,
    column_1based: usize,
    tab_size: usize,
    indent_size: usize,
    insert_spaces: bool,
    is_unshift: bool,
) -> String {
    let tab_size = tab_size.max(1);
    let indent_size = indent_size.max(1);
    let visible = visible_column_from_column(line, column_1based, tab_size);
    if insert_spaces {
        let stop = if is_unshift {
            prev_render_tab_stop(visible, indent_size)
        } else {
            next_render_tab_stop(visible, indent_size)
        };
        " ".repeat((stop / indent_size) * indent_size)
    } else {
        let stop = if is_unshift {
            prev_render_tab_stop(visible, tab_size)
        } else {
            next_render_tab_stop(visible, tab_size)
        };
        "\t".repeat(stop / tab_size)
    }
}

fn bracket_matches_line_end(text: &str, open: &str) -> bool {
    if open.is_empty() {
        return false;
    }
    let trimmed = text.trim_end();
    let Some(prefix) = trimmed.strip_suffix(open) else {
        return false;
    };
    let is_word = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    if open.chars().next().is_some_and(is_word)
        && prefix.chars().next_back().is_some_and(is_word)
    {
        return false;
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MarkerMoveSemantics {
    Defined,
    ForceStay,
}

fn adjust_marker_before_column(
    marker: usize,
    stick_to_previous: bool,
    check: usize,
    semantics: MarkerMoveSemantics,
) -> bool {
    if marker < check {
        return true;
    }
    if marker > check {
        return false;
    }
    match semantics {
        MarkerMoveSemantics::ForceStay => true,
        MarkerMoveSemantics::Defined => stick_to_previous,
    }
}

/// Update a tracked range through one edit using VS Code's interval-tree
/// `nodeAcceptEdit` semantics with non-moving markers.
fn accept_tracked_edit(
    node_start: &mut usize,
    node_end: &mut usize,
    start: usize,
    end: usize,
    text_len: usize,
    start_stick: bool,
    end_stick: bool,
) {
    let deleting = end.saturating_sub(start);
    let inserting = text_len;
    let common = deleting.min(inserting);
    let original_start = *node_start;
    let original_end = *node_end;
    let mut start_done = false;
    let mut end_done = false;

    let initial_move = if deleting > 0 {
        MarkerMoveSemantics::ForceStay
    } else {
        MarkerMoveSemantics::Defined
    };
    if adjust_marker_before_column(
        original_start,
        start_stick,
        start,
        initial_move,
    ) {
        start_done = true;
    }
    if adjust_marker_before_column(original_end, end_stick, start, initial_move) {
        end_done = true;
    }

    if common > 0 {
        let common_move = if deleting > inserting {
            MarkerMoveSemantics::ForceStay
        } else {
            MarkerMoveSemantics::Defined
        };
        if !start_done
            && adjust_marker_before_column(
                original_start,
                start_stick,
                start + common,
                common_move,
            )
        {
            start_done = true;
        }
        if !end_done
            && adjust_marker_before_column(
                original_end,
                end_stick,
                start + common,
                common_move,
            )
        {
            end_done = true;
        }
    }

    if !start_done
        && adjust_marker_before_column(
            original_start,
            start_stick,
            end,
            MarkerMoveSemantics::Defined,
        )
    {
        *node_start = start + inserting;
        start_done = true;
    }
    if !end_done
        && adjust_marker_before_column(
            original_end,
            end_stick,
            end,
            MarkerMoveSemantics::Defined,
        )
    {
        *node_end = start + inserting;
        end_done = true;
    }

    let delta = inserting as isize - deleting as isize;
    if !start_done {
        *node_start = (original_start as isize + delta).max(0) as usize;
    }
    if !end_done {
        *node_end = (original_end as isize + delta).max(0) as usize;
    }
    if *node_start > *node_end {
        *node_end = *node_start;
    }
}

/// Map a tracked linked-editing range through one replacement. Insertions at
/// either edge grow the range, mirroring VS Code's
/// `AlwaysGrowsWhenTypingAtEdges` decoration stickiness.
fn map_range_through_edit(
    range_start: usize,
    range_end: usize,
    edit_start: usize,
    edit_end: usize,
    inserted_len: usize,
) -> (usize, usize) {
    let deleting = edit_end.saturating_sub(edit_start);
    if deleting == 0 {
        if edit_start < range_start {
            return (range_start + inserted_len, range_end + inserted_len);
        }
        if edit_start > range_end {
            return (range_start, range_end);
        }
        return (range_start, range_end + inserted_len);
    }
    let delta = inserted_len as isize - deleting as isize;
    let new_start = if edit_end <= range_start {
        (range_start as isize + delta).max(0) as usize
    } else if edit_start >= range_end {
        range_start
    } else if edit_start <= range_start {
        edit_start
    } else {
        range_start
    };
    let new_end = if edit_end <= range_start {
        (range_end as isize + delta).max(0) as usize
    } else if edit_start >= range_end {
        range_end
    } else if edit_end >= range_end {
        edit_start + inserted_len
    } else {
        (range_end as isize + delta).max(0) as usize
    };
    if new_start > new_end {
        (new_start, new_start)
    } else {
        (new_start, new_end)
    }
}

fn linked_word_pattern_matches(pattern: &Regex, value: &str) -> bool {
    pattern
        .find(value)
        .is_some_and(|matched| matched.start() == 0 && matched.end() == value.len())
}

impl TextDocument {
    pub fn empty() -> Self {
        Self::from_text(None, "")
    }

    pub fn from_text(path: Option<PathBuf>, text: &str) -> Self {
        let text = normalize_newlines_cow(text);
        let rope = Rope::from_str(&text);
        let line_count = rope.line_count();
        let language = path
            .as_deref()
            .map(Language::from_path)
            .unwrap_or(Language::Plain);
        let mut syntax = SyntaxHighlighter::new(language);
        // `new` already resolved the language's syntax; avoid a second
        // registry lookup/lock and just initialize the per-line state.
        syntax.reset(line_count);
        TextDocument {
            path,
            language,
            selection: Selection::new(Position::default()),
            dirty: false,
            version: 0,
            disk_mtime: None,
            rope,
            undo: Vec::new(),
            redo: Vec::new(),
            syntax,
            goal_col: None,
            revision: 0,
            saved_revision: 0,
            next_revision: 1,
            changes: Vec::new(),
            snippet: None,
            linked_edit: None,
        }
    }

    pub fn open(path: &Path) -> std::io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
        };
        let mut doc = Self::from_text(Some(path.to_path_buf()), &text);
        doc.disk_mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
        Ok(doc)
    }

    /// Replace the buffer with fresh disk contents, clearing undo history and
    /// keeping the selection clamped. Used by the file watcher when a file
    /// changed on disk and the buffer has no unsaved edits.
    pub fn reload_from_disk(&mut self) -> std::io::Result<bool> {
        self.reload_from_disk_inner(false)
    }

    /// Replace the buffer with fresh disk contents regardless of mtime,
    /// discarding unsaved edits and clearing undo history. Used by Revert File.
    pub fn revert_from_disk(&mut self) -> std::io::Result<bool> {
        self.reload_from_disk_inner(true)
    }

    fn reload_from_disk_inner(&mut self, force: bool) -> std::io::Result<bool> {
        let Some(path) = self.path.clone() else {
            return Ok(false);
        };
        let mtime = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        if !force && mtime.is_some() && mtime == self.disk_mtime {
            return Ok(false);
        }
        let bytes = std::fs::read(&path)?;
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
        };
        let text = normalize_newlines_cow(&text);
        self.rope = Rope::from_str(&text);
        self.undo.clear();
        self.redo.clear();
        self.changes.clear();
        self.snippet = None;
        self.linked_edit = None;
        self.version = self.version.wrapping_add(1);
        self.syntax
            .set_language(self.language, self.rope.line_count());
        self.selection = Selection::between(
            self.clamp_pos(self.selection.anchor),
            self.clamp_pos(self.selection.cursor),
        );
        self.goal_col = None;
        self.revision = 0;
        self.saved_revision = 0;
        self.next_revision = 1;
        self.dirty = false;
        self.disk_mtime = mtime;
        Ok(true)
    }

    pub fn name(&self) -> String {
        self.path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled".to_string())
    }

    // ---- reading ----------------------------------------------------------

    pub fn line_count(&self) -> usize {
        self.rope.line_count()
    }

    /// The text of line `i` without its newline. Borrowed when it fits in one
    /// rope chunk.
    pub fn line(&self, i: usize) -> Cow<'_, str> {
        self.rope.line(i)
    }

    pub fn line_with_len(&self, i: usize) -> (Cow<'_, str>, usize) {
        self.rope.line_with_len(i)
    }

    pub fn line_owned(&self, i: usize) -> String {
        self.rope.line(i).into_owned()
    }

    pub fn line_len(&self, i: usize) -> usize {
        self.rope.line_len(i)
    }

    pub fn text(&self) -> String {
        self.rope.text()
    }

    pub fn char_len(&self) -> usize {
        self.rope.char_len()
    }

    pub fn chunk_count(&self) -> usize {
        self.rope.chunk_count()
    }

    pub fn cursor(&self) -> Position {
        self.selection.cursor
    }

    pub fn selected_range(&self) -> Option<(Position, Position)> {
        self.selection.range()
    }

    /// Clamp a position into the document.
    pub fn clamp_pos(&self, pos: Position) -> Position {
        let line = pos.line.min(self.line_count().saturating_sub(1));
        let col = pos.col.min(self.line_len(line));
        Position::new(line, col)
    }

    /// Clamp both range endpoints and keep them ordered. Clamping each endpoint
    /// independently can otherwise invert a raw ordered range when one endpoint
    /// clamps past the last line.
    fn clamp_range(&self, start: Position, end: Position) -> (Position, Position) {
        let mut start = self.clamp_pos(start);
        let mut end = self.clamp_pos(end);
        if start > end {
            std::mem::swap(&mut start, &mut end);
        }
        (start, end)
    }

    /// Global character offset of a position (clamped).
    pub fn offset_of(&self, pos: Position) -> usize {
        let pos = self.clamp_pos(pos);
        self.rope.line_start(pos.line) + pos.col
    }

    /// Position for a global character offset (clamped).
    pub fn position_of_offset(&self, offset: usize) -> Position {
        let offset = offset.min(self.rope.char_len());
        let mut lo = 0usize;
        let mut hi = self.rope.line_count();
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if self.rope.line_start(mid) <= offset {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let line = lo;
        let start = self.rope.line_start(line);
        Position::new(line, offset.saturating_sub(start))
    }

    pub fn slice(&self, start: Position, end: Position) -> String {
        let (start, end) = self.clamp_range(start, end);
        let s = self.rope.line_start(start.line) + start.col;
        let e = self.rope.line_start(end.line) + end.col;
        self.rope.slice(s, e)
    }

    pub fn selected_text(&self) -> String {
        match self.selected_range() {
            Some((a, b)) => self.slice(a, b),
            None => String::new(),
        }
    }

    pub fn text_before_pos(&self, pos: Position) -> String {
        self.slice(Position::default(), pos)
    }

    /// Matching bracket pair around the cursor. Considers the character at
    /// the cursor first, then the one just before it. Returns
    /// `(open_position, close_position)`. Scans at most `BRACKET_SCAN_LIMIT`
    /// characters so a huge unbalanced file cannot stall input.
    pub fn matching_bracket(&self) -> Option<(Position, Position)> {
        self.matching_bracket_origin()
            .map(|(_, open, close)| (open, close))
    }

    /// Returns `(origin, open, close)` where `origin` is the bracket at or
    /// immediately before the cursor that started the match.
    fn matching_bracket_origin(&self) -> Option<(Position, Position, Position)> {
        const BRACKET_SCAN_LIMIT: usize = 300_000;
        fn pair(ch: char) -> Option<(char, char, bool)> {
            match ch {
                '(' => Some(('(', ')', true)),
                ')' => Some(('(', ')', false)),
                '[' => Some(('[', ']', true)),
                ']' => Some(('[', ']', false)),
                '{' => Some(('{', '}', true)),
                '}' => Some(('{', '}', false)),
                _ => None,
            }
        }
        let cursor = self.cursor();
        let line_count = self.rope.line_count();
        let at = |p: Position| -> Option<char> {
            if p.line >= line_count || p.col >= self.line_len(p.line) {
                return None;
            }
            self.rope.char_at(self.rope.line_start(p.line) + p.col)
        };
        let (start_pos, ch) = match at(cursor) {
            Some(ch) if pair(ch).is_some() => (cursor, ch),
            _ => {
                if cursor.col == 0 {
                    return None;
                }
                let p = Position::new(cursor.line, cursor.col - 1);
                (p, at(p)?)
            }
        };
        let (open_ch, close_ch, forward) = pair(ch)?;
        let mut scanned = 0usize;
        if forward {
            let mut depth = 1i32;
            for li in start_pos.line..line_count {
                let line = self.line(li);
                let start_col = if li == start_pos.line {
                    start_pos.col + 1
                } else {
                    0
                };
                for (col, c) in line.chars().enumerate().skip(start_col) {
                    scanned += 1;
                    if scanned > BRACKET_SCAN_LIMIT {
                        return None;
                    }
                    if c == open_ch {
                        depth += 1;
                    } else if c == close_ch {
                        depth -= 1;
                        if depth == 0 {
                            return Some((start_pos, start_pos, Position::new(li, col)));
                        }
                    }
                }
            }
            None
        } else {
            let mut depth = 1i32;
            for li in (0..=start_pos.line).rev() {
                let line = self.line(li);
                let line_len = self.line_len(li);
                let end_col = if li == start_pos.line {
                    start_pos.col.min(line_len)
                } else {
                    line_len
                };
                let mut col = end_col;
                for c in line
                    .chars()
                    .rev()
                    .skip(line_len.saturating_sub(end_col))
                {
                    col -= 1;
                    scanned += 1;
                    if scanned > BRACKET_SCAN_LIMIT {
                        return None;
                    }
                    if c == close_ch {
                        depth += 1;
                    } else if c == open_ch {
                        depth -= 1;
                        if depth == 0 {
                            return Some((
                                start_pos,
                                Position::new(li, col),
                                start_pos,
                            ));
                        }
                    }
                }
            }
            None
        }
    }

    /// Move the cursor to the matching bracket (VS Code's Go to Bracket).
    pub fn jump_to_bracket(&mut self) -> bool {
        let Some((origin, open, close)) = self.matching_bracket_origin() else {
            return false;
        };
        let target = if origin == open { close } else { open };
        self.set_cursor(target, false);
        true
    }

    /// Select the matching bracket pair inclusive (VS Code's Select to Bracket).
    pub fn select_to_bracket(&mut self) -> bool {
        let Some((_, open, close)) = self.matching_bracket_origin() else {
            return false;
        };
        self.set_selection(
            open,
            Position::new(close.line, close.col + 1),
        );
        true
    }

    pub fn find_all(&self, query: &str, case_sensitive: bool, limit: usize) -> Vec<FindMatch> {
        self.find_all_with_options(
            query,
            FindOptions {
                case_sensitive,
                ..Default::default()
            },
            limit,
        )
    }

    /// Find matches honoring the find widget's case, whole-word, and regular
    /// expression options. The default literal path remains unchanged so the
    /// large-file search benchmark keeps its fast scanner.
    pub fn find_all_with_options(
        &self,
        query: &str,
        options: FindOptions,
        limit: usize,
    ) -> Vec<FindMatch> {
        let mut out = Vec::new();
        if query.is_empty() || limit == 0 {
            return out;
        }
        let FindOptions {
            case_sensitive,
            whole_word,
            regex,
            selection,
        } = options;
        let selection = selection.map(|(a, b)| if a <= b { (a, b) } else { (b, a) });
        let in_bounds = |start: Position, end: Position| {
            selection.is_none_or(|(sel_start, sel_end)| start >= sel_start && end <= sel_end)
        };
        if regex {
            // Regex search runs over the whole document so patterns can span
            // newlines; `m` keeps `^`/`$` matching line boundaries as VS Code's
            // find regex does.
            let pattern: Cow<'_, str> = if case_sensitive {
                Cow::Owned(format!("(?m){query}"))
            } else {
                Cow::Owned(format!("(?mi){query}"))
            };
            let Ok(regex) = fancy_regex::Regex::new(&pattern) else {
                return out;
            };
            let text = self.rope.text();
            let mut last_byte = 0usize;
            let mut last_char = 0usize;
            for found in regex.find_iter(&text).flatten() {
                let (bstart, bend) = (found.start(), found.end());
                if bend <= bstart {
                    continue;
                }
                if whole_word && !is_word_boundary(&text, bstart, bend) {
                    continue;
                }
                let char_start = last_char + text[last_byte..bstart].chars().count();
                let char_end = char_start + text[bstart..bend].chars().count();
                last_byte = bend;
                last_char = char_end;
                let start = self.position_of_offset(char_start);
                let end = self.position_of_offset(char_end);
                if !in_bounds(start, end) {
                    continue;
                }
                out.push(FindMatch { start, end });
                if out.len() >= limit {
                    break;
                }
            }
            return out;
        }
        let ascii_ci = !case_sensitive && query.is_ascii();
        let needle_folded: Cow<'_, str> = if case_sensitive {
            Cow::Borrowed(query)
        } else {
            Cow::Owned(query.chars().flat_map(|ch| ch.to_lowercase()).collect())
        };
        let needle_chars = needle_folded.chars().count();
        let finder = memchr::memmem::Finder::new(needle_folded.as_bytes());
        let qbytes = query.as_bytes();
        self.rope.for_each_line_while(|li, line| {
            if ascii_ci && line.is_ascii() {
                let hay = line.as_bytes();
                let mut from = 0usize;
                while from <= hay.len() {
                    let first = qbytes[0].to_ascii_lowercase();
                    let upper = first.to_ascii_uppercase();
                    let found = if upper != first {
                        memchr::memchr2(first, upper, &hay[from..])
                    } else {
                        memchr::memchr(first, &hay[from..])
                    };
                    let Some(rel) = found else {
                        break;
                    };
                    let bstart = from + rel;
                    let bend = bstart + qbytes.len();
                    if bend > hay.len() {
                        from = bstart + 1;
                        continue;
                    }
                    if !hay[bstart..bend].eq_ignore_ascii_case(qbytes) {
                        from = bstart + 1;
                        continue;
                    }
                    if whole_word && !is_word_boundary_bytes(hay, bstart, bend) {
                        from = bend.max(bstart + 1);
                        continue;
                    }
                    let start = Position::new(li, bstart);
                    let end = Position::new(li, bend);
                    if !in_bounds(start, end) {
                        from = bend.max(bstart + 1);
                        continue;
                    }
                    out.push(FindMatch { start, end });
                    if out.len() >= limit {
                        return false;
                    }
                    from = bend.max(bstart + 1);
                }
                return true;
            }
            if case_sensitive {
                let hay = line.as_bytes();
                let mut from = 0usize;
                let mut cursor_byte = 0usize;
                let mut cursor_col = 0usize;
                while from <= hay.len() {
                    let Some(rel) = finder.find(&hay[from..]) else {
                        break;
                    };
                    let bstart = from + rel;
                    let bend = bstart + needle_folded.len();
                    cursor_col += line[cursor_byte..bstart].chars().count();
                    let start_col = cursor_col;
                    let end_col = start_col + needle_chars;
                    from = bend.max(bstart + 1);
                    cursor_byte = from;
                    cursor_col = end_col;
                    if whole_word && !is_word_boundary(line, bstart, bend) {
                        continue;
                    }
                    let start = Position::new(li, start_col);
                    let end = Position::new(li, end_col);
                    if in_bounds(start, end) {
                        out.push(FindMatch { start, end });
                        if out.len() >= limit {
                            return false;
                        }
                    }
                }
                return true;
            }
            // Case-insensitive on a non-ASCII line: lowercase may expand a
            // character (İ -> i + combining dot), so keep a mapping from each
            // folded character back to the original character index.
            let mut folded = String::with_capacity(line.len());
            let mut folded_orig: Vec<usize> = Vec::with_capacity(line.chars().count());
            for (orig_idx, ch) in line.chars().enumerate() {
                for lower in ch.to_lowercase() {
                    folded.push(lower);
                    folded_orig.push(orig_idx);
                }
            }
            let line_chars = folded_orig.len();
            let orig_char_bytes: Vec<usize> = if whole_word {
                line.char_indices()
                    .map(|(byte, _)| byte)
                    .chain(std::iter::once(line.len()))
                    .collect()
            } else {
                Vec::new()
            };
            let hay = folded.as_bytes();
            let mut from = 0usize;
            let mut cursor_byte = 0usize;
            let mut folded_cursor = 0usize;
            while from <= hay.len() {
                let Some(rel) = finder.find(&hay[from..]) else {
                    break;
                };
                let bstart = from + rel;
                let bend = bstart + needle_folded.len();
                let folded_start =
                    folded_cursor + folded[cursor_byte..bstart].chars().count();
                let folded_end = folded_start + needle_chars;
                let start_col = folded_orig
                    .get(folded_start)
                    .copied()
                    .unwrap_or(line_chars.saturating_sub(1));
                let end_col = folded_orig
                    .get(folded_end.saturating_sub(1))
                    .map(|orig| orig + 1)
                    .unwrap_or(start_col);
                from = bend.max(bstart + 1);
                cursor_byte = from;
                folded_cursor = folded_end;
                if whole_word {
                    let orig_start = orig_char_bytes
                        .get(start_col)
                        .copied()
                        .unwrap_or(line.len());
                    let orig_end = orig_char_bytes
                        .get(end_col)
                        .copied()
                        .unwrap_or(line.len());
                    if !is_word_boundary(line, orig_start, orig_end) {
                        continue;
                    }
                }
                let start = Position::new(li, start_col);
                let end = Position::new(li, end_col);
                if in_bounds(start, end) {
                    out.push(FindMatch { start, end });
                    if out.len() >= limit {
                        return false;
                    }
                }
            }
            true
        });
        out
    }

    // ---- change log for incremental sync ----------------------------------

    /// Drain the edits since the last call.
    pub fn take_changes(&mut self) -> Vec<DocumentChange> {
        std::mem::take(&mut self.changes)
    }

    /// Borrow the pending incremental changes (shared by LSP/exthost sync).
    pub fn changes(&self) -> &[DocumentChange] {
        &self.changes
    }

    pub fn clear_changes(&mut self) {
        self.changes.clear();
    }

    pub fn has_changes(&self) -> bool {
        !self.changes.is_empty()
    }

    // ---- syntax -----------------------------------------------------------

    pub fn highlight_line(&mut self, idx: usize) -> Vec<Token> {
        self.syntax.tokens_for(&self.rope, idx).to_vec()
    }

    /// Borrow the cached token slice for `idx` without cloning it.
    pub fn highlight_line_ref(&mut self, idx: usize) -> &[Token] {
        self.syntax.tokens_for(&self.rope, idx)
    }

    pub fn syntax_enabled(&self) -> bool {
        self.syntax.is_enabled_for(&self.rope)
    }

    pub fn set_language(&mut self, lang: Language) {
        self.language = lang;
        self.syntax.set_language(lang, self.rope.line_count());
        self.linked_edit = None;
    }

    // ---- cursor movement --------------------------------------------------

    fn break_coalesce(&mut self) {
        if let Some(last) = self.undo.last_mut() {
            last.coalesce = Coalesce::None;
        }
    }

    pub fn set_cursor(&mut self, pos: Position, extend: bool) {
        let pos = self.clamp_pos(pos);
        if extend {
            if self.selection.is_empty() {
                self.selection.anchor = self.selection.cursor;
            }
            self.selection.cursor = pos;
        } else {
            self.selection = Selection::new(pos);
        }
        self.goal_col = None;
        self.break_coalesce();
    }

    pub fn set_selection(&mut self, anchor: Position, cursor: Position) {
        self.selection = Selection {
            anchor: self.clamp_pos(anchor),
            cursor: self.clamp_pos(cursor),
        };
        self.goal_col = None;
        self.break_coalesce();
    }

    /// Compute the cursor destination for `motion` from `old`, preserving a
    /// vertical goal column across short lines. Returns the clamped position
    /// and the goal column to remember for the next vertical motion.
    pub(crate) fn motion_target(
        &self,
        old: Position,
        motion: Motion,
        goal_col: Option<usize>,
    ) -> (Position, Option<usize>) {
        let line_count = self.rope.line_count();
        let mut goal: Option<usize> = None;
        let new = match motion {
            Motion::Left => {
                if old.col > 0 {
                    Position::new(old.line, old.col - 1)
                } else if old.line > 0 {
                    Position::new(old.line - 1, self.line_len(old.line - 1))
                } else {
                    old
                }
            }
            Motion::Right => {
                if old.col < self.line_len(old.line) {
                    Position::new(old.line, old.col + 1)
                } else if old.line + 1 < line_count {
                    Position::new(old.line + 1, 0)
                } else {
                    old
                }
            }
            Motion::Up => {
                let g = goal_col.unwrap_or(old.col);
                goal = Some(g);
                if old.line > 0 {
                    Position::new(old.line - 1, g.min(self.line_len(old.line - 1)))
                } else {
                    Position::new(0, g.min(self.line_len(0)))
                }
            }
            Motion::Down => {
                let g = goal_col.unwrap_or(old.col);
                goal = Some(g);
                if old.line + 1 < line_count {
                    Position::new(old.line + 1, g.min(self.line_len(old.line + 1)))
                } else {
                    Position::new(old.line, g.min(self.line_len(old.line)))
                }
            }
            Motion::WordLeft => self.word_left(old),
            Motion::WordRight => self.word_right(old),
            Motion::Home => {
                let line = self.line(old.line);
                let first_non_ws = line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
                if old.col == first_non_ws {
                    Position::new(old.line, 0)
                } else {
                    Position::new(old.line, first_non_ws)
                }
            }
            Motion::End => Position::new(old.line, self.line_len(old.line)),
            Motion::DocStart => Position::new(0, 0),
            Motion::DocEnd => {
                let last = line_count - 1;
                Position::new(last, self.line_len(last))
            }
            Motion::PageUp(n) => {
                let target = old.line.saturating_sub(n.max(1));
                Position::new(target, old.col.min(self.line_len(target)))
            }
            Motion::PageDown(n) => {
                let target = (old.line + n.max(1)).min(line_count - 1);
                Position::new(target, old.col.min(self.line_len(target)))
            }
        };
        (self.clamp_pos(new), goal)
    }

    pub fn move_cursor(&mut self, motion: Motion, extend: bool) {
        self.break_coalesce();
        let old = self.selection.cursor;
        let (new, goal) = self.motion_target(old, motion, self.goal_col);
        if extend {
            if self.selection.is_empty() {
                self.selection.anchor = old;
            }
            self.selection.cursor = new;
        } else {
            self.selection = Selection::new(new);
        }
        self.goal_col = goal;
    }

    fn word_left(&self, mut pos: Position) -> Position {
        let pattern = self
            .language
            .language_configuration()
            .and_then(|c| c.word_pattern.clone());
        let is_word = |c: char| is_word_char_with(c, pattern.as_ref());
        let mut guard = 0;
        loop {
            guard += 1;
            if guard > 100_000 {
                return pos;
            }
            if pos.col == 0 {
                if pos.line == 0 {
                    return pos;
                }
                pos = Position::new(pos.line - 1, self.line_len(pos.line - 1));
                continue;
            }
            let len = self.line_len(pos.line);
            let line_start = self.rope.line_start(pos.line);
            let mut i = pos.col.min(len);
            while i > 0 && !is_word(self.rope.char_at(line_start + i - 1).unwrap_or('\0')) {
                i -= 1;
            }
            while i > 0 && is_word(self.rope.char_at(line_start + i - 1).unwrap_or('\0')) {
                i -= 1;
            }
            if i == pos.col {
                i = pos.col - 1;
            }
            return Position::new(pos.line, i);
        }
    }

    fn word_right(&self, mut pos: Position) -> Position {
        let pattern = self
            .language
            .language_configuration()
            .and_then(|c| c.word_pattern.clone());
        let is_word = |c: char| is_word_char_with(c, pattern.as_ref());
        let mut guard = 0;
        loop {
            guard += 1;
            if guard > 100_000 {
                return pos;
            }
            let len = self.line_len(pos.line);
            if pos.col >= len {
                if pos.line + 1 >= self.rope.line_count() {
                    return pos;
                }
                pos = Position::new(pos.line + 1, 0);
                continue;
            }
            let line_start = self.rope.line_start(pos.line);
            let mut i = pos.col;
            // skip punctuation/whitespace, then move to the end of the next word
            while i < len && !is_word(self.rope.char_at(line_start + i).unwrap_or('\0')) {
                i += 1;
            }
            while i < len && is_word(self.rope.char_at(line_start + i).unwrap_or('\0')) {
                i += 1;
            }
            if i == pos.col {
                i = (pos.col + 1).min(len);
            }
            return Position::new(pos.line, i);
        }
    }

    pub fn select_all(&mut self) {
        let last = self.rope.line_count() - 1;
        self.selection = Selection::between(
            Position::new(0, 0),
            Position::new(last, self.line_len(last)),
        );
        self.goal_col = None;
        self.break_coalesce();
    }

    /// Word range under a cursor for smart selection, honoring the language
    /// word pattern. Unlike `select_word_at` this does not fall back to
    /// punctuation or whitespace runs.
    fn smart_select_word_at(&self, pos: Position) -> Option<(Position, Position)> {
        let pos = self.clamp_pos(pos);
        let pattern = self
            .language
            .language_configuration()
            .and_then(|c| c.word_pattern.clone());
        let is_word = |c: char| is_word_char_with(c, pattern.as_ref());
        let len = self.line_len(pos.line);
        if len == 0 {
            return None;
        }
        let line_start = self.rope.line_start(pos.line);
        let at = |i: usize| self.rope.char_at(line_start + i).unwrap_or('\0');
        let idx = if pos.col < len && is_word(at(pos.col)) {
            pos.col
        } else if pos.col > 0 && is_word(at(pos.col - 1)) {
            pos.col - 1
        } else {
            return None;
        };
        let mut s = idx;
        let mut e = idx + 1;
        while s > 0 && is_word(at(s - 1)) {
            s -= 1;
        }
        while e < len && is_word(at(e)) {
            e += 1;
        }
        Some((Position::new(pos.line, s), Position::new(pos.line, e)))
    }

    /// VS Code's `WordSelectionRangeProvider` subword split: camelCase
    /// humps plus `_`/`-` boundaries.
    fn smart_select_subword_range(
        &self,
        word: (Position, Position),
        pos: Position,
    ) -> Option<(Position, Position)> {
        let (start_pos, end_pos) = word;
        if start_pos.line != end_pos.line {
            return None;
        }
        let line = self.line(start_pos.line);
        let chars: Vec<char> = line
            .chars()
            .skip(start_pos.col)
            .take(end_pos.col.saturating_sub(start_pos.col))
            .collect();
        if chars.is_empty() {
            return None;
        }
        let offset = pos.col.saturating_sub(start_pos.col).min(chars.len());
        let mut start = offset as isize;
        let mut last: Option<char> = None;
        while start >= 0 {
            let ch = chars.get(start as usize).copied();
            if start as usize != offset {
                if matches!(ch, Some('_') | Some('-')) {
                    break;
                }
            }
            if let (Some(c), Some(l)) = (ch, last) {
                if c.is_ascii_lowercase() && l.is_ascii_uppercase() {
                    break;
                }
            }
            last = ch;
            start -= 1;
        }
        let sub_start = (start + 1) as usize;
        let mut end = offset;
        while end < chars.len() {
            let ch = chars[end];
            if ch.is_ascii_uppercase() && last.is_some_and(|l| l.is_ascii_lowercase()) {
                break;
            }
            if ch == '_' || ch == '-' {
                break;
            }
            last = Some(ch);
            end += 1;
        }
        if sub_start < end {
            Some((
                Position::new(start_pos.line, start_pos.col + sub_start),
                Position::new(start_pos.line, start_pos.col + end),
            ))
        } else {
            None
        }
    }

    fn first_non_whitespace_col(&self, line: usize) -> Option<usize> {
        self.line(line)
            .chars()
            .position(|c| c != ' ' && c != '\t')
    }

    /// 0-based exclusive end column of the last non-whitespace character,
    /// matching VS Code's `getLineLastNonWhitespaceColumn` (1-based).
    fn last_non_whitespace_end_col(&self, line: usize) -> Option<usize> {
        let text = self.line(line);
        let total = text.chars().count();
        text.chars()
            .rev()
            .enumerate()
            .find(|(_, c)| *c != ' ' && *c != '\t')
            .map(|(rev, _)| total - rev)
    }

    fn push_bracket_selection_ranges(
        &self,
        pos: Position,
        pairs: &[(char, char)],
        out: &mut Vec<(Position, Position)>,
    ) {
        const BRACKET_SCAN_LIMIT: usize = 300_000;
        let char_len = self.char_len();
        let origin = self.offset_of(pos).min(char_len);
        let mut pending: std::collections::HashMap<char, std::collections::VecDeque<(Position, Position)>> =
            std::collections::HashMap::new();
        let mut counts: std::collections::HashMap<char, i32> =
            std::collections::HashMap::new();

        // Scan right: collect closing brackets that have no matching opener to
        // their right. These are candidates for enclosing pairs.
        let right_end = origin.saturating_add(BRACKET_SCAN_LIMIT).min(char_len);
        let mut off = origin;
        while off < right_end {
            let Some(ch) = self.rope.char_at(off) else {
                break;
            };
            if let Some((open, _)) = pairs.iter().find(|(open, _)| *open == ch) {
                *counts.entry(*open).or_insert(0) += 1;
            } else if let Some((open, _)) = pairs.iter().find(|(_, close)| *close == ch) {
                let count = counts.entry(*open).or_insert(0);
                *count -= 1;
                if *count < 0 {
                    *count = 0;
                    let start = self.position_of_offset(off);
                    let end = self.position_of_offset(off + 1);
                    pending.entry(*open).or_default().push_back((start, end));
                }
            }
            off += 1;
        }

        // Scan left from the cursor: match opening brackets against the
        // closing brackets collected on the right.
        counts.clear();
        let left_start = origin.saturating_sub(BRACKET_SCAN_LIMIT);
        let mut off = origin;
        while off > left_start {
            off -= 1;
            let Some(ch) = self.rope.char_at(off) else {
                continue;
            };
            if let Some((open, _)) = pairs.iter().find(|(_, close)| *close == ch) {
                *counts.entry(*open).or_insert(0) += 1;
            } else if let Some((open, _)) = pairs.iter().find(|(open, _)| *open == ch) {
                let count = counts.entry(*open).or_insert(0);
                *count -= 1;
                if *count < 0 {
                    *count = 0;
                    if let Some(closing) = pending
                        .get_mut(open)
                        .and_then(|queue| queue.pop_front())
                    {
                        let open_start = self.position_of_offset(off);
                        let open_end = self.position_of_offset(off + 1);
                        let inner = (open_end, closing.0);
                        let outer = (open_start, closing.1);
                        out.push(inner);
                        out.push(outer);
                        self.push_bracket_leading(outer, out);
                    }
                }
            }
        }
    }

    fn push_bracket_leading(&self, bracket: (Position, Position), out: &mut Vec<(Position, Position)>) {
        if bracket.0.line == bracket.1.line {
            return;
        }
        let start_line = bracket.0.line;
        if let Some(col) = self.first_non_whitespace_col(start_line) {
            if col != bracket.0.col {
                out.push((Position::new(start_line, col), bracket.1));
                out.push((Position::new(start_line, 0), bracket.1));
            }
        }
        if start_line > 0 {
            let above = start_line - 1;
            if let Some(col) = self.first_non_whitespace_col(above) {
                let last_col = self.last_non_whitespace_end_col(above);
                if col == bracket.0.col && last_col.is_some_and(|end| end != col) {
                    out.push((Position::new(above, col), bracket.1));
                    out.push((Position::new(above, 0), bracket.1));
                }
            }
        }
    }

    /// Local fallback matching VS Code smart-select (`expandSelection` /
    /// `shrinkSelection`) when no language server or extension provider is
    /// available. Returns nested ranges from innermost to outermost.
    pub(crate) fn local_selection_ranges(&self, pos: Position) -> Vec<(Position, Position)> {
        let pos = self.clamp_pos(pos);
        let mut raw: Vec<(Position, Position)> = Vec::new();
        let config = self.language.language_configuration();
        let pairs: Vec<(char, char)> = match config.as_ref().and_then(|c| c.brackets.as_deref()) {
            Some(list) => list
                .iter()
                .filter_map(|(open, close)| {
                    let mut o = open.chars();
                    let mut c = close.chars();
                    let open_ch = o.next()?;
                    let close_ch = c.next()?;
                    (o.next().is_none() && c.next().is_none())
                        .then_some((open_ch, close_ch))
                })
                .collect(),
            None => builtin_bracket_pairs()
                .iter()
                .filter_map(|(open, close)| {
                    Some((open.chars().next()?, close.chars().next()?))
                })
                .collect(),
        };
        if !pairs.is_empty() {
            self.push_bracket_selection_ranges(pos, &pairs, &mut raw);
        }
        if let Some(word) = self.smart_select_word_at(pos) {
            if let Some(sub) = self.smart_select_subword_range(word, pos) {
                raw.push(sub);
            }
            raw.push(word);
        }
        let line_len = self.line_len(pos.line);
        if line_len > 0
            && self.line(pos.line).chars().all(|c| c == ' ' || c == '\t')
        {
            raw.push((
                Position::new(pos.line, 0),
                Position::new(pos.line, line_len),
            ));
        }
        let last_line = self.line_count().saturating_sub(1);
        raw.push((
            Position::new(0, 0),
            Position::new(last_line, self.line_len(last_line)),
        ));

        raw.retain(|&(start, end)| start <= pos && pos <= end);
        raw.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut chain: Vec<(Position, Position)> = Vec::with_capacity(raw.len());
        for range in raw {
            let Some(&last) = chain.last() else {
                chain.push(range);
                continue;
            };
            if range != last && range.0 <= last.0 && last.1 <= range.1 {
                chain.push(range);
            }
        }
        let Some(&first) = chain.first() else {
            return chain;
        };
        let mut out = Vec::with_capacity(chain.len() + 2);
        out.push(first);
        for pair in chain.windows(2) {
            let prev = pair[0];
            let cur = pair[1];
            if cur.0.line != prev.0.line || cur.1.line != prev.1.line {
                let no_ws = match (
                    self.first_non_whitespace_col(prev.0.line),
                    self.last_non_whitespace_end_col(prev.1.line),
                ) {
                    (Some(s), Some(e)) => Some((
                        Position::new(prev.0.line, s),
                        Position::new(prev.1.line, e),
                    )),
                    _ => None,
                };
                if let Some(no_ws) = no_ws {
                    if no_ws != prev
                        && no_ws.0 <= prev.0
                        && prev.1 <= no_ws.1
                        && cur.0 <= no_ws.0
                        && no_ws.1 <= cur.1
                        && cur != no_ws
                    {
                        out.push(no_ws);
                    }
                }
                let full = (
                    Position::new(prev.0.line, 0),
                    Position::new(prev.1.line, self.line_len(prev.1.line)),
                );
                if full != prev
                    && full.0 <= prev.0
                    && prev.1 <= full.1
                    && no_ws != Some(full)
                    && cur.0 <= full.0
                    && full.1 <= cur.1
                    && cur != full
                {
                    out.push(full);
                }
            }
            out.push(cur);
        }
        out
    }

    pub fn select_word_at(&mut self, pos: Position) {
        let pos = self.clamp_pos(pos);
        let pattern = self
            .language
            .language_configuration()
            .and_then(|c| c.word_pattern.clone());
        let is_word = |c: char| is_word_char_with(c, pattern.as_ref());
        let len = self.line_len(pos.line);
        if len == 0 {
            self.set_cursor(pos, false);
            return;
        }
        let line_start = self.rope.line_start(pos.line);
        let idx = pos.col.min(len.saturating_sub(1));
        let ch_at = |i: usize| self.rope.char_at(line_start + i).unwrap_or('\0');
        let (mut s, mut e);
        let start_ch = ch_at(idx);
        if is_word(start_ch) {
            s = idx;
            e = idx + 1;
            while s > 0 && is_word(ch_at(s - 1)) {
                s -= 1;
            }
            while e < len && is_word(ch_at(e)) {
                e += 1;
            }
        } else if start_ch.is_whitespace() {
            s = idx;
            e = idx + 1;
            while s > 0 && ch_at(s - 1).is_whitespace() {
                s -= 1;
            }
            while e < len && ch_at(e).is_whitespace() {
                e += 1;
            }
        } else {
            s = idx;
            e = idx + 1;
            while s > 0 && !is_word(ch_at(s - 1)) && !ch_at(s - 1).is_whitespace() {
                s -= 1;
            }
            while e < len && !is_word(ch_at(e)) && !ch_at(e).is_whitespace() {
                e += 1;
            }
        }
        self.selection = Selection::between(Position::new(pos.line, s), Position::new(pos.line, e));
        self.goal_col = None;
        self.break_coalesce();
    }

    pub fn select_line_at(&mut self, line: usize) {
        let count = self.rope.line_count();
        let line = line.min(count.saturating_sub(1));
        let anchor = Position::new(line, 0);
        let cursor = if line + 1 < count {
            Position::new(line + 1, 0)
        } else {
            Position::new(line, self.line_len(line))
        };
        self.selection = Selection::between(anchor, cursor);
        self.goal_col = None;
        self.break_coalesce();
    }

    /// Expand the primary selection to the next line (VS Code's
    /// `expandLineSelection` / Ctrl+L). The anchor moves to the start of the
    /// first selected line and the end grows one line down, stopping at the
    /// end of the last line.
    pub fn expand_line_selection(&mut self) {
        let next = self.expand_line_selection_state(self.selection);
        self.selection = next;
        self.goal_col = None;
        self.break_coalesce();
    }

    pub(crate) fn expand_line_selection_state(&self, selection: Selection) -> Selection {
        let line_count = self.line_count();
        if line_count == 0 {
            return selection;
        }
        let (start, end) = selection.normalized();
        let start_line = start.line.min(line_count - 1);
        let end_line = end.line.min(line_count - 1);
        let anchor = Position::new(start_line, 0);
        let cursor = if end_line + 1 >= line_count {
            Position::new(end_line, self.line_len(end_line))
        } else {
            Position::new(end_line + 1, 0)
        };
        Selection::between(anchor, cursor)
    }

    // ---- editing ----------------------------------------------------------

    pub(crate) fn end_of_text(start: Position, text: &str) -> Position {
        let newlines = memchr::memchr_iter(b'\n', text.as_bytes()).count();
        if newlines == 0 {
            Position::new(start.line, start.col + text.chars().count())
        } else {
            let last = text.rsplit('\n').next().unwrap_or("");
            Position::new(start.line + newlines, last.chars().count())
        }
    }

    /// Low-level replace of `[start, end)` with `text`: no undo, no selection.
    /// Returns the removed text and records a `DocumentChange`.
    fn replace_span(&mut self, start: Position, end: Position, text: &str) -> String {
        let (start, end) = self.clamp_range(start, end);
        let start_offset = self.offset_of(start);
        let end_offset = self.offset_of(end);
        let inserted_len = text.chars().count();
        if let Some(state) = self.linked_edit.as_mut() {
            for (range_start, range_end) in &mut state.ranges {
                let (new_start, new_end) = map_range_through_edit(
                    *range_start,
                    *range_end,
                    start_offset,
                    end_offset,
                    inserted_len,
                );
                *range_start = new_start;
                *range_end = new_end;
            }
        }
        self.replace_span_valid(start, end, text)
    }

    /// `replace_span` for positions that are already clamped and ordered.
    fn replace_span_valid(&mut self, start: Position, end: Position, text: &str) -> String {
        let sl = start.line;
        let el = end.line;
        let start_col = start.col;
        let end_col = end.col;
        let s_off = self.rope.line_start(sl) + start_col;
        let e_off = self.rope.line_start(el) + end_col;
        let start_utf16 = {
            let line = self.rope.line(sl);
            utf16_col(&line, start_col)
        };
        let end_utf16 = {
            let line = self.rope.line(el);
            utf16_col(&line, end_col)
        };
        let old_text = self.rope.slice(s_off, e_off);
        let single_line_edit = sl == el && !old_text.contains('\n') && !text.contains('\n');
        self.rope.replace(s_off, e_off, text);
        self.version = self.version.wrapping_add(1);
        if single_line_edit {
            self.syntax.on_single_line_edit(sl);
        } else {
            self.syntax.on_lines_changed(self.rope.line_count(), sl);
        }
        self.changes.push(DocumentChange {
            start,
            end,
            start_utf16,
            end_utf16,
            removed: old_text.clone(),
            inserted: text.to_string(),
        });
        if self.changes.len() > 4096 {
            let drop = self.changes.len() / 2;
            self.changes.drain(..drop);
        }
        old_text
    }

    fn refresh_dirty(&mut self) {
        self.dirty = self.revision != self.saved_revision;
    }

    fn commit(
        &mut self,
        start: Position,
        end: Position,
        text: &str,
        selection_after: Selection,
        coalesce: Coalesce,
    ) {
        let (start, end) = self.clamp_range(start, end);
        #[derive(Clone, Copy)]
        enum EditKind {
            None,
            Main(usize),
            RepeatStop(usize),
            Mirror(usize),
            LinkedMirror,
        }

        struct PendingOp {
            orig_start: usize,
            orig_end: usize,
            replacement: String,
            new_len: usize,
            kind: EditKind,
        }

        let edit_start_offset = self.offset_of(start);
        let edit_end_offset = self.offset_of(end);
        let inserted_chars = text.chars().count();
        let was_snippet_active = self.snippet.is_some();
        let linked_before = self.linked_edit.take().and_then(|state| {
            if was_snippet_active {
                return None;
            }
            let &(ref_start, ref_end) = state.ranges.first()?;
            let old_ref_text = self.rope.slice(ref_start, ref_end);
            Some((state, old_ref_text))
        });

        // Snapshot the snippet target and derive the new value before mutating
        // the document. Collapsed point stops cover their current value text
        // immediately before the point.
        let snippet_target = self.snippet.as_ref().and_then(|session| {
            let (ordinal, index) = session.edit_target(edit_start_offset, edit_end_offset)?;
            if index == 0 {
                return None;
            }
            let (span_start, _) = session.stop_span(ordinal)?;
            let old_value = session.values.get(&index).cloned().unwrap_or_default();
            let old_chars: Vec<char> = old_value.chars().collect();
            let rel_start = edit_start_offset
                .saturating_sub(span_start)
                .min(old_chars.len());
            let rel_end = edit_end_offset
                .saturating_sub(span_start)
                .min(old_chars.len());
            let mut new_value: String = old_chars.iter().take(rel_start).collect();
            new_value.push_str(text);
            new_value.extend(old_chars.iter().skip(rel_end));
            Some((ordinal, index, new_value))
        });

        // Repeated stops and transformed mirrors are extra edits that belong
        // to the same undo entry as the main edit.
        let mut ops: Vec<PendingOp> = Vec::new();
        let mut main_kind = EditKind::None;
        if let Some((ordinal, index, new_value)) = &snippet_target {
            let session = self.snippet.as_ref().expect("snippet checked above");
            main_kind = EditKind::Main(*ordinal);
            for (other_ordinal, stop) in session.stops.iter().enumerate() {
                if other_ordinal == *ordinal || stop.index != *index {
                    continue;
                }
                let (s, e) = session
                    .stop_span(other_ordinal)
                    .unwrap_or((stop.start, stop.end));
                let replacement = new_value.clone();
                ops.push(PendingOp {
                    orig_start: s,
                    orig_end: e,
                    new_len: replacement.chars().count(),
                    replacement,
                    kind: EditKind::RepeatStop(other_ordinal),
                });
            }
            for (mirror_index, mirror) in session.mirrors.iter().enumerate() {
                if mirror.index != *index {
                    continue;
                }
                let replacement = apply_snippet_transform(
                    new_value,
                    &mirror.regex,
                    &mirror.format,
                    &mirror.options,
                );
                ops.push(PendingOp {
                    orig_start: mirror.start,
                    orig_end: mirror.end,
                    new_len: replacement.chars().count(),
                    replacement,
                    kind: EditKind::Mirror(mirror_index),
                });
            }
        }
        ops.sort_by(|a, b| {
            b.orig_start
                .cmp(&a.orig_start)
                .then_with(|| b.orig_end.cmp(&a.orig_end))
        });

        let before = self.selection;
        let main_old_text = self.replace_span_valid(start, end, text);
        let before_rev = self.revision;
        let after_rev = self.next_revision;
        self.next_revision = self.next_revision.wrapping_add(1);
        self.revision = after_rev;
        self.redo.clear();
        let main_delta =
            inserted_chars as isize - (edit_end_offset.saturating_sub(edit_start_offset)) as isize;
        let mut undo_edits = vec![UndoEdit {
            start,
            old_text: main_old_text,
            new_text: text.to_string(),
        }];
        let mut all_ops: Vec<PendingOp> = vec![PendingOp {
            orig_start: edit_start_offset,
            orig_end: edit_end_offset,
            replacement: text.to_string(),
            new_len: inserted_chars,
            kind: main_kind,
        }];

        // Linked editing: edits intersecting the reference range mirror the
        // new reference value into every linked range in the same undo entry.
        let mut linked_after: Option<LinkedEditState> = None;
        let mut linked_ops: Vec<(usize, usize, PendingOp)> = Vec::new();
        if let Some((state, old_ref_text)) = linked_before {
            let (ref_start, ref_end) = state.ranges[0];
            let intersects = if edit_start_offset == edit_end_offset {
                ref_start <= edit_start_offset && edit_start_offset <= ref_end
            } else {
                edit_start_offset < ref_end && edit_end_offset > ref_start
            };
            if intersects {
                let (new_rs, new_re) = map_range_through_edit(
                    ref_start,
                    ref_end,
                    edit_start_offset,
                    edit_end_offset,
                    inserted_chars,
                );
                if new_re > new_rs {
                    let new_ref = self.rope.slice(new_rs, new_re);
                    let pattern_ok = state
                        .word_pattern
                        .as_ref()
                        .is_none_or(|pattern| linked_word_pattern_matches(pattern, &new_ref));
                    if pattern_ok {
                        let old_len = ref_end - ref_start;
                        let mut post_spans: Vec<(usize, usize)> =
                            Vec::with_capacity(state.ranges.len());
                        post_spans.push((new_rs, new_re));
                        let mut valid = true;
                        for &(ms, me) in state.ranges.iter().skip(1) {
                            let overlap = if edit_start_offset == edit_end_offset {
                                ms < edit_start_offset && edit_start_offset < me
                            } else {
                                edit_start_offset < me && edit_end_offset > ms
                            };
                            if overlap {
                                valid = false;
                                break;
                            }
                            let post_start = if edit_start_offset == edit_end_offset {
                                if edit_start_offset <= ms {
                                    ms + inserted_chars
                                } else {
                                    ms
                                }
                            } else if edit_end_offset <= ms {
                                ((ms as isize) + main_delta).max(0) as usize
                            } else if edit_start_offset >= me {
                                ms
                            } else {
                                valid = false;
                                break;
                            };
                            post_spans.push((post_start, post_start + old_len));
                        }
                        if valid {
                            let new_ref_len = new_ref.chars().count();
                            let link_delta = new_ref_len as isize - old_len as isize;
                            let mut final_spans = Vec::with_capacity(post_spans.len());
                            let before_ref = post_spans
                                .iter()
                                .skip(1)
                                .filter(|&&(_, end)| end <= new_rs)
                                .count();
                            let ref_start_final =
                                ((new_rs as isize) + before_ref as isize * link_delta).max(0)
                                    as usize;
                            final_spans.push((ref_start_final, ref_start_final + new_ref_len));
                            for (index, &(post_start, _)) in
                                post_spans.iter().enumerate().skip(1)
                            {
                                let before = post_spans
                                    .iter()
                                    .enumerate()
                                    .skip(1)
                                    .filter(|&(other, &(start, _))| {
                                        other != index && start < post_start
                                    })
                                    .count();
                                let final_start =
                                    ((post_start as isize) + before as isize * link_delta).max(0)
                                        as usize;
                                final_spans.push((final_start, final_start + new_ref_len));
                            }
                            let mut ordered = final_spans.clone();
                            ordered.sort_unstable();
                            if ordered.windows(2).all(|pair| pair[0].1 <= pair[1].0) {
                                if new_ref != old_ref_text {
                                    for &(post_start, post_end) in post_spans.iter().skip(1) {
                                        let replacement = new_ref.clone();
                                        linked_ops.push((
                                            post_start,
                                            post_end,
                                            PendingOp {
                                                orig_start: post_start,
                                                orig_end: post_end,
                                                new_len: new_ref_len,
                                                replacement,
                                                kind: EditKind::LinkedMirror,
                                            },
                                        ));
                                    }
                                }
                                linked_after = Some(LinkedEditState {
                                    ranges: final_spans,
                                    word_pattern: state.word_pattern,
                                });
                            }
                        }
                    }
                }
            }
        }

        // selection_after is relative to the document after the main edit;
        // track its offsets while the mirror/repeated-stop edits are applied.
        let sel_anchor = self.clamp_pos(selection_after.anchor);
        let sel_cursor = self.clamp_pos(selection_after.cursor);
        let mut anchor_offset = self.offset_of(sel_anchor);
        let mut cursor_offset = self.offset_of(sel_cursor);

        // Move extra edits into post-main coordinates. They are disjoint from
        // the main edit, so an extra before it is unchanged and one after it
        // shifts by the main delta. Apply from the end of the document toward
        // the start so the remaining coordinates stay valid.
        let mut doc_ops: Vec<(usize, usize, PendingOp)> = Vec::new();
        for op in ops {
            let (doc_start, doc_end) = if op.orig_end <= edit_start_offset {
                (op.orig_start, op.orig_end)
            } else if op.orig_start >= edit_end_offset {
                (
                    (op.orig_start as isize + main_delta).max(0) as usize,
                    (op.orig_end as isize + main_delta).max(0) as usize,
                )
            } else {
                // Nested/overlapping snippet ranges are unusual; skipping is
                // safer than corrupting unrelated text.
                continue;
            };
            doc_ops.push((doc_start, doc_end, op));
        }
        doc_ops.extend(linked_ops);
        doc_ops.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (doc_start, doc_end, op) in doc_ops {
            let start_pos = self.position_of_offset(doc_start);
            let end_pos = self.position_of_offset(doc_end);
            let old_text = self.replace_span_valid(start_pos, end_pos, &op.replacement);
            let delta = op.new_len as isize - doc_end.saturating_sub(doc_start) as isize;
            if doc_end <= anchor_offset && delta != 0 {
                anchor_offset = (anchor_offset as isize + delta).max(0) as usize;
            }
            if doc_end <= cursor_offset && delta != 0 {
                cursor_offset = (cursor_offset as isize + delta).max(0) as usize;
            }
            undo_edits.push(UndoEdit {
                start: start_pos,
                old_text,
                new_text: op.replacement.clone(),
            });
            all_ops.push(op);
        }
        self.linked_edit = linked_after;

        // Recompute all snippet stop/mirror offsets against the final document
        // in pre-edit coordinates. Offsets at an insertion point use left
        // affinity for a range start and right affinity for a range end.
        if let Some(session) = self.snippet.as_mut() {
            let mut ordered: Vec<&PendingOp> = all_ops.iter().collect();
            ordered.sort_by(|a, b| {
                a.orig_start
                    .cmp(&b.orig_start)
                    .then_with(|| a.orig_end.cmp(&b.orig_end))
            });
            let map_offset = |p: usize, right_affinity: bool| -> usize {
                let mut shift = 0isize;
                for op in &ordered {
                    if p < op.orig_start {
                        return (p as isize + shift).max(0) as usize;
                    }
                    if p == op.orig_start && op.orig_start == op.orig_end {
                        let start = (p as isize + shift).max(0) as usize;
                        return if right_affinity {
                            start + op.new_len
                        } else {
                            start
                        };
                    }
                    if p <= op.orig_start {
                        return (p as isize + shift).max(0) as usize;
                    }
                    if p <= op.orig_end {
                        let start = (op.orig_start as isize + shift).max(0) as usize;
                        return start + op.new_len;
                    }
                    shift += op.new_len as isize
                        - (op.orig_end as isize - op.orig_start as isize);
                }
                (p as isize + shift).max(0) as usize
            };

            let old_effective: Vec<(usize, usize)> = (0..session.stops.len())
                .map(|ordinal| {
                    let stop = &session.stops[ordinal];
                    session
                        .stop_span(ordinal)
                        .unwrap_or((stop.start, stop.end))
                })
                .collect();
            let old_stops: Vec<(usize, usize)> = session
                .stops
                .iter()
                .map(|stop| (stop.start, stop.end))
                .collect();
            let old_mirrors: Vec<(usize, usize)> = session
                .mirrors
                .iter()
                .map(|mirror| (mirror.start, mirror.end))
                .collect();

            let mut stop_spans: Vec<(usize, usize)> = Vec::with_capacity(old_stops.len());
            for (ordinal, &(old_start, old_end)) in old_stops.iter().enumerate() {
                let (eff_start, eff_end) = old_effective[ordinal];
                let was_point = old_start == old_end;
                let mut span = if was_point {
                    let point = map_offset(old_end, true);
                    (point, point)
                } else {
                    (
                        map_offset(old_start, false),
                        map_offset(old_end, true),
                    )
                };
                for op in &ordered {
                    match op.kind {
                        EditKind::Main(o) if o == ordinal => {
                            if was_point {
                                let point = map_offset(old_end, true);
                                span = (point, point);
                            } else if op.orig_start == eff_start && op.orig_end == eff_end {
                                let point = map_offset(eff_end, true);
                                span = (point, point);
                            } else {
                                span = (
                                    map_offset(old_start, false),
                                    map_offset(old_end, true),
                                );
                            }
                        }
                        EditKind::RepeatStop(o) if o == ordinal => {
                            // Repeated stops receive the full replacement value
                            // and collapse to a point at its end.
                            let point = map_offset(op.orig_end, true);
                            span = (point, point);
                        }
                        _ => {}
                    }
                }
                stop_spans.push(span);
            }
            let mut mirror_spans: Vec<(usize, usize)> = old_mirrors
                .iter()
                .map(|&(start, end)| {
                    (map_offset(start, false), map_offset(end, true))
                })
                .collect();
            for op in &ordered {
                if let EditKind::Mirror(mirror_index) = op.kind {
                    if let Some(span) = mirror_spans.get_mut(mirror_index) {
                        *span = (
                            map_offset(op.orig_start, false),
                            map_offset(op.orig_end, true),
                        );
                    }
                }
            }
            for (stop, (s, e)) in session.stops.iter_mut().zip(stop_spans) {
                stop.start = s;
                stop.end = e;
            }
            for (mirror, (s, e)) in session.mirrors.iter_mut().zip(mirror_spans) {
                mirror.start = s;
                mirror.end = e;
            }
            if let Some((ordinal, index, new_value)) = snippet_target {
                session.values.insert(index, new_value);
                session.current = ordinal;
            }
        }

        let anchor = self.position_of_offset(anchor_offset);
        let cursor = self.position_of_offset(cursor_offset);
        let after = Selection::between(self.clamp_pos(anchor), self.clamp_pos(cursor));

        // Only plain single-edit entries created outside snippet mode may
        // coalesce with the previous entry.
        let mut merged = false;
        if !was_snippet_active && undo_edits.len() == 1 {
            let current = &undo_edits[0];
            if let Some(last) = self.undo.last_mut() {
                if last.edits.len() == 1 {
                    let edit = &mut last.edits[0];
                    match coalesce {
                        Coalesce::Insert
                            if last.coalesce == Coalesce::Insert
                                && edit.new_text.len() < 4096 =>
                        {
                            if Self::end_of_text(edit.start, &edit.new_text) == start
                                && start == end
                            {
                                edit.new_text.push_str(&current.new_text);
                                last.after = after;
                                last.after_rev = after_rev;
                                merged = true;
                            }
                        }
                        Coalesce::Backspace
                            if last.coalesce == Coalesce::Backspace && edit.new_text.is_empty() =>
                        {
                            if edit.start == end {
                                edit.old_text = format!("{}{}", current.old_text, edit.old_text);
                                edit.start = start;
                                last.after = after;
                                last.after_rev = after_rev;
                                merged = true;
                            }
                        }
                        Coalesce::Delete
                            if last.coalesce == Coalesce::Delete && edit.new_text.is_empty() =>
                        {
                            if edit.start == start {
                                edit.old_text.push_str(&current.old_text);
                                last.after = after;
                                last.after_rev = after_rev;
                                merged = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if !merged {
            let entry_coalesce = if was_snippet_active || undo_edits.len() > 1 {
                Coalesce::None
            } else {
                coalesce
            };
            self.undo.push(UndoEntry {
                edits: undo_edits,
                before,
                after,
                coalesce: entry_coalesce,
                before_rev,
                after_rev,
            });
            if self.undo.len() > 2000 {
                self.undo.remove(0);
            }
        }
        self.selection = after;
        self.refresh_dirty();
        self.goal_col = None;
    }

    pub fn insert_text(&mut self, text: &str) {
        let text = normalize_newlines_cow(text);
        if text.is_empty() {
            return;
        }
        let (start, end) = match self.selected_range() {
            Some(r) => r,
            None => {
                let c = self.cursor();
                (c, c)
            }
        };
        let single_char = text.chars().count() == 1 && text != "\n";
        let coalesce = if start == end && single_char {
            Coalesce::Insert
        } else {
            Coalesce::None
        };
        let after = Self::end_of_text(start, &text);
        self.commit(start, end, &text, Selection::new(after), coalesce);
    }

    pub fn insert_char(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.insert_text(c.encode_utf8(&mut buf));
    }

    /// Replace `[start, end)` with `text` as one undoable edit, leaving the
    /// cursor after the inserted text.
    pub fn apply_edit(&mut self, start: Position, end: Position, text: &str) {
        let text = normalize_newlines_cow(text);
        let (start, end) = self.clamp_range(start, end);
        let after = Self::end_of_text(start, &text);
        self.commit(start, end, &text, Selection::new(after), Coalesce::None);
    }

    /// Expand a VS Code snippet at the cursor/selection, insert its text as a
    /// single edit, and activate its tab stops. Returns false only when the
    /// snippet has no valid stops to install.
    pub fn insert_snippet(&mut self, snippet_text: &str, file_path: Option<&Path>) -> bool {
        let (start, end) = match self.selected_range() {
            Some(range) => range,
            None => {
                let cursor = self.cursor();
                (cursor, cursor)
            }
        };
        self.insert_snippet_in_range(start, end, snippet_text, file_path)
    }

    /// Expand a VS Code snippet replacing `[start, end)` as one undoable edit
    /// and activate its tab stops. Used by completion items that carry an
    /// explicit range and `insertTextFormat = 2`.
    pub fn insert_snippet_in_range(
        &mut self,
        start: Position,
        end: Position,
        snippet_text: &str,
        file_path: Option<&Path>,
    ) -> bool {
        let snippet = parse_snippet(snippet_text, file_path);
        self.snippet = None;
        self.linked_edit = None;
        let (start, end) = self.clamp_range(start, end);
        let base = self.offset_of(start);
        if snippet.text.is_empty() {
            if start != end {
                self.apply_edit(start, end, "");
            } else {
                self.set_cursor(start, false);
            }
        } else {
            self.apply_edit(start, end, &snippet.text);
        }
        let mut stops = snippet.stops;
        let mut mirrors = snippet.mirrors;
        let char_len = self.char_len();
        for stop in &mut stops {
            stop.start = base.saturating_add(stop.start).min(char_len);
            stop.end = base.saturating_add(stop.end).min(char_len);
        }
        for mirror in &mut mirrors {
            mirror.start = base.saturating_add(mirror.start).min(char_len);
            mirror.end = base.saturating_add(mirror.end).min(char_len);
        }
        if stops.is_empty() {
            self.snippet = None;
            return false;
        }
        // Only an implicit/explicit final $0 means there is nothing to fill
        // in: place the cursor there and leave snippet mode inactive.
        if stops[0].index == 0 {
            let pos = self.position_of_offset(stops[0].start);
            self.set_cursor(pos, false);
            self.snippet = None;
            return true;
        }
        self.snippet = Some(ActiveSnippet {
            stops,
            current: 0,
            mirrors,
            values: snippet.values,
        });
        self.select_snippet_stop(0);
        true
    }

    pub fn snippet_active(&self) -> bool {
        self.snippet.is_some()
    }

    /// Cancel snippet mode without reverting already inserted text.
    pub fn cancel_snippet(&mut self) -> bool {
        if self.snippet.take().is_none() {
            return false;
        }
        let cursor = self.cursor();
        self.set_cursor(cursor, false);
        true
    }

    /// Install LSP linked-editing ranges, with the reference range first.
    /// Ranges must be non-empty, non-overlapping and contain identical text.
    pub fn set_linked_editing(
        &mut self,
        ranges: &[(Position, Position)],
        word_pattern: Option<&str>,
    ) -> bool {
        self.linked_edit = None;
        if ranges.is_empty() || ranges.len() > 64 || self.snippet.is_some() {
            return false;
        }
        let mut offsets = Vec::with_capacity(ranges.len());
        for &(start, end) in ranges {
            let start = self.offset_of(self.clamp_pos(start));
            let end = self.offset_of(self.clamp_pos(end));
            if start >= end {
                return false;
            }
            offsets.push((start, end));
        }
        let reference = self.rope.slice(offsets[0].0, offsets[0].1);
        if offsets
            .iter()
            .skip(1)
            .any(|&(start, end)| self.rope.slice(start, end) != reference)
        {
            return false;
        }
        let mut ordered = offsets.clone();
        ordered.sort_unstable();
        if ordered.windows(2).any(|pair| pair[0].1 > pair[1].0) {
            return false;
        }
        let word_pattern = match word_pattern.filter(|pattern| !pattern.is_empty()) {
            Some(pattern) => match Regex::new(pattern) {
                Ok(regex) => Some(regex),
                Err(_) => return false,
            },
            None => None,
        };
        self.linked_edit = Some(LinkedEditState {
            ranges: offsets,
            word_pattern,
        });
        true
    }

    pub fn clear_linked_editing(&mut self) {
        self.linked_edit = None;
    }

    pub fn linked_editing_active(&self) -> bool {
        self.linked_edit.is_some()
    }

    /// Current linked-editing ranges in document coordinates (reference first).
    pub fn linked_editing_ranges(&self) -> Vec<(Position, Position)> {
        let Some(state) = self.linked_edit.as_ref() else {
            return Vec::new();
        };
        state
            .ranges
            .iter()
            .map(|&(start, end)| {
                (
                    self.position_of_offset(start),
                    self.position_of_offset(end),
                )
            })
            .collect()
    }

    /// True when `pos` lies in the reference range (inclusive of edges).
    pub fn linked_editing_reference_contains(&self, pos: Position) -> bool {
        let Some(state) = self.linked_edit.as_ref() else {
            return false;
        };
        let offset = self.offset_of(self.clamp_pos(pos));
        state
            .ranges
            .first()
            .is_some_and(|&(start, end)| start <= offset && offset <= end)
    }

    fn select_snippet_stop(&mut self, index: usize) {
        let Some(stop) = self
            .snippet
            .as_ref()
            .and_then(|snippet| snippet.stops.get(index))
            .cloned()
        else {
            return;
        };
        let start = self.position_of_offset(stop.start);
        let end = self.position_of_offset(stop.end);
        if start == end {
            self.set_cursor(start, false);
        } else {
            self.set_selection(start, end);
        }
    }

    /// Navigate to the next/previous snippet tab stop. Tab on the final stop
    /// exits snippet mode; Shift+Tab on the first stop is consumed without
    /// indenting the document.
    pub fn snippet_tab(&mut self, forward: bool) -> bool {
        let Some(session) = self.snippet.as_ref() else {
            return false;
        };
        let Some(current_stop) = session.stops.get(session.current) else {
            return false;
        };
        let current_index = current_stop.index;
        let target = if forward {
            session
                .stops
                .iter()
                .enumerate()
                .skip(session.current + 1)
                .find(|(_, stop)| stop.index != current_index)
                .map(|(index, _)| index)
        } else {
            let first_current = session
                .stops
                .iter()
                .position(|stop| stop.index == current_index)
                .unwrap_or(session.current);
            session.stops[..first_current]
                .iter()
                .rev()
                .map(|stop| stop.index)
                .find(|index| *index != current_index)
                .and_then(|previous_index| {
                    session
                        .stops
                        .iter()
                        .position(|stop| stop.index == previous_index)
                })
        };
        let Some(target) = target else {
            if forward {
                self.cancel_snippet();
            }
            return true;
        };
        if let Some(stop) = session.stops.get(target).cloned() {
            if stop.index == 0 {
                self.snippet = None;
                let pos = self.position_of_offset(stop.start);
                self.set_cursor(pos, false);
                return true;
            }
        }
        if let Some(session) = self.snippet.as_mut() {
            session.current = target;
        }
        self.select_snippet_stop(target);
        true
    }

    /// Typing a character from the keyboard: auto-closes configured pairs and
    /// quotes, overtypes a matching closing character, and otherwise inserts
    /// normally.
    pub fn type_char(&mut self, ch: char) {
        if let Some((s, e)) = self.selected_range() {
            let mut buf = [0u8; 4];
            let text = ch.encode_utf8(&mut buf);
            let after = Self::end_of_text(s, text);
            self.commit(s, e, text, Selection::new(after), Coalesce::None);
            return;
        }
        let config = self.language.language_configuration();
        let pairs: &[AutoClosingPair] =
            match config.as_ref().and_then(|c| c.auto_closing_pairs.as_deref()) {
                Some(pairs) => pairs,
                None => builtin_auto_closing_pairs(),
            };
        let c = self.cursor();
        let line_len = self.line_len(c.line);
        let line_start = self.rope.line_start(c.line);
        let next = if c.col < line_len {
            self.rope.char_at(line_start + c.col)
        } else {
            None
        };
        let prev = if c.col > 0 {
            self.rope.char_at(line_start + c.col - 1)
        } else {
            None
        };

        if next == Some(ch)
            && pairs
                .iter()
                .any(|pair| single_char(&pair.close) == Some(ch))
        {
            self.set_cursor(Position::new(c.line, c.col + 1), false);
            return;
        }
        let mut matched: Option<&AutoClosingPair> = None;
        for pair in pairs {
            if single_char(&pair.open) == Some(ch) {
                matched = Some(pair);
                break;
            }
        }
        if matched.is_none() {
            for pair in pairs {
                if pair.open.chars().count() > 1 {
                    let mut open_rev = pair.open.chars().rev();
                    if open_rev.next() != Some(ch) {
                        continue;
                    }
                    let mut pos = c.col;
                    let mut ok = true;
                    for expected in open_rev {
                        if pos == 0 {
                            ok = false;
                            break;
                        }
                        pos -= 1;
                        if self.rope.char_at(line_start + pos) != Some(expected) {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        matched = Some(pair);
                        break;
                    }
                }
            }
        }
        if let Some(pair) = matched {
            let quote = pair.open == pair.close && single_char(&pair.open).is_some();
            let before_ok = !quote || !prev.is_some_and(|p| p.is_alphanumeric() || p == '_');
            let close_first = pair.close.chars().next();
            let suffix_matches = |pattern: &str| -> bool {
                let mut col = c.col;
                for expected in pattern.chars() {
                    if col >= line_len
                        || self.rope.char_at(line_start + col) != Some(expected)
                    {
                        return false;
                    }
                    col += 1;
                }
                true
            };
            let after_ok = match next {
                None => true,
                Some(n) => {
                    n.is_whitespace()
                        || matches!(n, ')' | ']' | '}' | ',' | ';' | ':' | '.')
                        || (quote && Some(n) == close_first)
                        || (pair.close.chars().count() > 1 && suffix_matches(&pair.close))
                }
            };
            if before_ok && after_ok {
                let text = format!("{}{}", ch, pair.close);
                let cursor = Position::new(c.line, c.col + 1);
                self.commit(c, c, &text, Selection::new(cursor), Coalesce::None);
                return;
            }
        }
        self.insert_char(ch);
    }

    /// Comment or uncomment the selected lines (or the current line) using the
    /// language's line-comment prefix. Returns false for languages without one.
    pub fn toggle_line_comment(&mut self) -> bool {
        self.line_comment_selection(LineCommentMode::Toggle)
    }

    /// Add a line comment to the selected/current lines even when already
    /// commented (`editor.action.addCommentLine`).
    pub fn add_line_comment(&mut self) -> bool {
        self.line_comment_selection(LineCommentMode::Add)
    }

    /// Remove a line comment from the selected/current lines when present
    /// (`editor.action.removeCommentLine`).
    pub fn remove_line_comment(&mut self) -> bool {
        self.line_comment_selection(LineCommentMode::Remove)
    }

    fn line_comment_selection(&mut self, mode: LineCommentMode) -> bool {
        let mut state = [self.selection];
        if !self.line_comment_multi(&mut state, mode) {
            return false;
        }
        self.selection = state[0];
        true
    }

    /// Apply a line-comment operation across one or more selections as a
    /// single atomic edit. `states[0]` is the primary selection.
    pub(crate) fn line_comment_multi(
        &mut self,
        states: &mut [Selection],
        mode: LineCommentMode,
    ) -> bool {
        let Some(prefix) = self.language.line_comment() else {
            return false;
        };
        let prefix_core = prefix.trim_end();
        if prefix_core.is_empty() || states.is_empty() {
            return false;
        }
        let no_indent = self
            .language
            .language_configuration()
            .is_some_and(|config| config.line_comment_no_indent);
        let prefix_chars = prefix.chars().count();
        let last_doc_line = self.line_count().saturating_sub(1);

        #[derive(Clone, Copy)]
        enum Change {
            None,
            Insert { at: usize, count: usize },
            Remove { at: usize, count: usize },
        }

        let mut ranges: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(states.len());
        for (index, state) in states.iter().enumerate() {
            let (s, e) = state.normalized();
            let s = self.clamp_pos(s);
            let e = self.clamp_pos(e);
            let first = s.line.min(last_doc_line);
            let mut last = e.line.min(last_doc_line);
            if e.col == 0 && e.line > s.line {
                last = last.saturating_sub(1).max(first);
            }
            if last < first {
                last = first;
            }
            ranges.push((first, last, s.col, index));
        }
        let mut order: Vec<usize> = (0..ranges.len()).collect();
        order.sort_by_key(|&i| (ranges[i].0, ranges[i].2, ranges[i].3));

        let comment_start = |line: &str| -> Option<usize> {
            let trimmed = line.trim_start();
            if !trimmed.starts_with(prefix_core) {
                return None;
            }
            Some(line[..line.len() - trimmed.len()].chars().count())
        };

        // Claim overlapping lines once in document order so a shared line
        // never receives two comment edits.
        let mut changes: std::collections::BTreeMap<usize, Change> =
            std::collections::BTreeMap::new();
        for &i in &order {
            let (first, last, _, _) = ranges[i];
            let active_lines: Vec<usize> = (first..=last)
                .filter(|line| !changes.contains_key(line))
                .collect();
            if active_lines.is_empty() {
                continue;
            }
            let mut has_non_empty = false;
            let mut all_commented = true;
            for &line_idx in &active_lines {
                let line = self.line_owned(line_idx);
                if line.trim().is_empty() {
                    continue;
                }
                has_non_empty = true;
                if comment_start(&line).is_none() {
                    all_commented = false;
                }
            }
            let should_remove = match mode {
                LineCommentMode::Toggle => has_non_empty && all_commented,
                LineCommentMode::Add => false,
                LineCommentMode::Remove => true,
            };
            for &line_idx in &active_lines {
                let line = self.line_owned(line_idx);
                let change = if should_remove {
                    match comment_start(&line) {
                        Some(indent_chars) => {
                            let byte_at = byte_of_col(&line, indent_chars);
                            let rest = &line[byte_at..];
                            let mut cut = prefix_core.len();
                            if rest[cut..].starts_with(' ') {
                                cut += 1;
                            }
                            let removed_chars = rest[..cut].chars().count();
                            Change::Remove {
                                at: indent_chars,
                                count: removed_chars,
                            }
                        }
                        None => Change::None,
                    }
                } else {
                    let indent_chars = line.chars().take_while(|ch| ch.is_whitespace()).count();
                    let insert_col = if no_indent { 0 } else { indent_chars };
                    Change::Insert {
                        at: insert_col,
                        count: prefix_chars,
                    }
                };
                changes.insert(line_idx, change);
            }
        }

        let mut edits: Vec<(Position, Position, &str)> = Vec::new();
        for (&line_idx, change) in &changes {
            match change {
                Change::None => {}
                Change::Insert { at, .. } => {
                    let pos = Position::new(line_idx, *at);
                    edits.push((pos, pos, prefix));
                }
                Change::Remove { at, count } => {
                    edits.push((
                        Position::new(line_idx, *at),
                        Position::new(line_idx, at + count),
                        "",
                    ));
                }
            }
        }
        if edits.is_empty() {
            return false;
        }

        let adjust = |p: Position| -> Position {
            match changes.get(&p.line) {
                Some(Change::Insert { at, count }) => Position::new(
                    p.line,
                    if p.col >= *at { p.col + count } else { p.col },
                ),
                Some(Change::Remove { at, count }) => {
                    if p.col >= at + count {
                        Position::new(p.line, p.col - count)
                    } else if p.col > *at {
                        Position::new(p.line, *at)
                    } else {
                        p
                    }
                }
                _ => p,
            }
        };
        let mapped: Vec<Selection> = states
            .iter()
            .map(|state| Selection::between(adjust(state.anchor), adjust(state.cursor)))
            .collect();
        if !self.apply_edits_atomic(&edits, mapped[0]) {
            return false;
        }
        for (state, result) in states.iter_mut().zip(mapped) {
            *state = result;
        }
        true
    }

    fn plan_toggle_block_comment(
        &self,
        state: Selection,
        start_token_raw: &str,
        end_token_raw: &str,
    ) -> Option<SelectionEditPlan> {
        let state = Selection::between(self.clamp_pos(state.anchor), self.clamp_pos(state.cursor));
        let insert_space = true;
        let (sel_start, sel_end) = state
            .range()
            .unwrap_or_else(|| (state.cursor, state.cursor));
        let start_line_text = self.line_owned(sel_start.line);
        let end_line_text = if sel_end.line == sel_start.line {
            start_line_text.clone()
        } else {
            self.line_owned(sel_end.line)
        };
        let start_token_len = start_token_raw.chars().count();
        let end_token_len = end_token_raw.chars().count();

        let mut start_idx = find_last_token_at_or_before(
            &start_line_text,
            start_token_raw,
            sel_start.col + start_token_len,
        );
        let mut end_idx = find_first_token_from(
            &end_line_text,
            end_token_raw,
            sel_end.col.saturating_sub(end_token_len),
        );
        if let (Some(si), Some(ei)) = (start_idx, end_idx) {
            let mut force_add = false;
            if sel_start.line == sel_end.line {
                let a = si + start_token_len;
                let b = ei;
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                let between_start = byte_of_col(&start_line_text, lo);
                let between_end = byte_of_col(&start_line_text, hi);
                if start_line_text[between_start..between_end].contains(end_token_raw) {
                    force_add = true;
                }
            } else {
                let after_start = byte_of_col(&start_line_text, si + start_token_len);
                let before_end = byte_of_col(&end_line_text, ei);
                if start_line_text[after_start..].contains(end_token_raw)
                    || end_line_text[..before_end].contains(end_token_raw)
                {
                    force_add = true;
                }
            }
            if force_add {
                start_idx = None;
                end_idx = None;
            }
        }

        if let (Some(si), Some(ei)) = (start_idx, end_idx) {
            // Remove an existing comment, treating optional padding spaces as
            // part of the delimiters when present.
            let mut start_token = start_token_raw.to_string();
            let mut end_token = end_token_raw.to_string();
            let mut end_idx = ei;
            if insert_space {
                let after_start = si + start_token_len;
                if self
                    .line(sel_start.line)
                    .chars()
                    .nth(after_start)
                    .is_some_and(|ch| ch == ' ')
                {
                    start_token.push(' ');
                }
                if end_idx > 0
                    && self
                        .line(sel_end.line)
                        .chars()
                        .nth(end_idx - 1)
                        .is_some_and(|ch| ch == ' ')
                {
                    end_token.insert(0, ' ');
                    end_idx -= 1;
                }
            }
            let start_token_len = start_token.chars().count();
            let end_token_len = end_token.chars().count();
            let inner_start = Position::new(sel_start.line, si + start_token_len);
            let inner_end = Position::new(sel_end.line, end_idx);
            let comment_start = Position::new(inner_start.line, si);
            let comment_end = Position::new(inner_end.line, end_idx + end_token_len);
            if inner_start >= inner_end {
                return Some(SelectionEditPlan {
                    edits: vec![(comment_start, comment_end, String::new())],
                    selection_after: Selection::new(comment_start),
                });
            }
            let cursor = if inner_start.line == inner_end.line {
                Position::new(
                    inner_end.line,
                    inner_end.col.saturating_sub(start_token_len),
                )
            } else {
                inner_end
            };
            return Some(SelectionEditPlan {
                edits: vec![
                    (comment_start, inner_start, String::new()),
                    (inner_end, comment_end, String::new()),
                ],
                selection_after: Selection::between(comment_start, cursor),
            });
        }

        // No matching pair found: add a block comment.
        if sel_start == sel_end {
            let text = format!("{start_token_raw}  {end_token_raw}");
            let cursor = Self::end_of_text(sel_start, &format!("{start_token_raw} "));
            return Some(SelectionEditPlan {
                edits: vec![(sel_start, sel_start, text)],
                selection_after: Selection::new(cursor),
            });
        }
        let start_ins = if insert_space {
            format!("{start_token_raw} ")
        } else {
            start_token_raw.to_string()
        };
        let end_ins = if insert_space {
            format!(" {end_token_raw}")
        } else {
            end_token_raw.to_string()
        };
        let anchor = Self::end_of_text(sel_start, &start_ins);
        let cursor = shift_position_after_insert(sel_end, sel_start, &start_ins);
        Some(SelectionEditPlan {
            edits: vec![
                (sel_start, sel_start, start_ins),
                (sel_end, sel_end, end_ins),
            ],
            selection_after: Selection::between(anchor, cursor),
        })
    }

    /// Toggle a block comment around the selection (or at the cursor) using
    /// the language's block-comment delimiters, matching VS Code's
    /// BlockCommentCommand behavior. Returns false when unsupported.
    pub fn toggle_block_comment(&mut self) -> bool {
        let Some((start_token_raw, end_token_raw)) = self.language.block_comment() else {
            return false;
        };
        if start_token_raw.is_empty() || end_token_raw.is_empty() {
            return false;
        }
        let plan = self.plan_toggle_block_comment(
            self.selection,
            &start_token_raw,
            &end_token_raw,
        );
        self.apply_plan_single(plan)
    }

    /// Toggle block comments for every selection as one atomic edit.
    pub(crate) fn toggle_block_comment_multi(&mut self, states: &mut [Selection]) -> bool {
        let Some((start_token_raw, end_token_raw)) = self.language.block_comment() else {
            return false;
        };
        if start_token_raw.is_empty() || end_token_raw.is_empty() {
            return false;
        }
        let original = states.to_vec();
        let plans: Vec<Option<SelectionEditPlan>> = original
            .iter()
            .map(|state| {
                self.plan_toggle_block_comment(*state, &start_token_raw, &end_token_raw)
            })
            .collect();
        self.apply_selection_plans_multi(states, plans)
    }

    /// Move the selected lines (or the current line) one line up or down,
    /// matching VS Code's Move Line Up/Down commands. Returns true when the
    /// buffer changed.
    pub fn move_lines(&mut self, down: bool) -> bool {
        let line_count = self.line_count();
        let original = self.selection;
        let (start, end) = original.normalized();
        let reversed = original.anchor > original.cursor;

        if down && end.line + 1 >= line_count {
            return false;
        }
        if !down && start.line == 0 {
            return false;
        }

        let s_start = start;
        let mut s_end = end;
        let mut move_end_position_down = false;
        if s_start.line < s_end.line && s_end.col == 0 {
            move_end_position_down = true;
            s_end = Position::new(s_end.line - 1, self.line_len(s_end.line - 1));
        }

        let make_selection = |a: Position, b: Position| {
            if reversed {
                Selection::between(b, a)
            } else {
                Selection::between(a, b)
            }
        };

        // Moving an empty line swaps it with the adjacent line's content while
        // keeping the cursor on the empty line (VS Code's empty-line path).
        if s_start.line == s_end.line && self.line_len(s_start.line) == 0 {
            let line = s_start.line;
            let other = if down { line + 1 } else { line - 1 };
            if self.line_len(other) == 0 {
                return false;
            }
            let other_text = self.line_owned(other);
            let other_len = other_text.chars().count();
            let selection_after = Selection::new(Position::new(other, 0));
            if down {
                let edits = [
                    (
                        Position::new(line, 0),
                        Position::new(line, 0),
                        other_text.as_str(),
                    ),
                    (
                        Position::new(other, 0),
                        Position::new(other, other_len),
                        "",
                    ),
                ];
                return self.apply_edits_atomic(&edits, selection_after);
            }
            let edits = [
                (
                    Position::new(other, 0),
                    Position::new(other, other_len),
                    "",
                ),
                (
                    Position::new(line, 0),
                    Position::new(line, 0),
                    other_text.as_str(),
                ),
            ];
            return self.apply_edits_atomic(&edits, selection_after);
        }

        if down {
            let moving_line = s_end.line + 1;
            let moving_text = self.line_owned(moving_line);
            let insert_text = format!("{moving_text}\n");
            let edits = [
                (
                    Position::new(s_start.line, 0),
                    Position::new(s_start.line, 0),
                    insert_text.as_str(),
                ),
                (
                    Position::new(moving_line - 1, self.line_len(moving_line - 1)),
                    Position::new(moving_line, self.line_len(moving_line)),
                    "",
                ),
            ];
            let new_start = Position::new(s_start.line + 1, s_start.col);
            let mut new_end = Position::new(s_end.line + 1, s_end.col);
            if move_end_position_down {
                new_end = Position::new(new_end.line + 1, 0);
            }
            self.apply_edits_atomic(&edits, make_selection(new_start, new_end))
        } else {
            let moving_line = s_start.line - 1;
            let moving_text = self.line_owned(moving_line);
            let insert_text = format!("\n{moving_text}");
            let edits = [
                (
                    Position::new(moving_line, 0),
                    Position::new(moving_line + 1, 0),
                    "",
                ),
                (
                    Position::new(s_end.line, self.line_len(s_end.line)),
                    Position::new(s_end.line, self.line_len(s_end.line)),
                    insert_text.as_str(),
                ),
            ];
            let new_start = Position::new(s_start.line - 1, s_start.col);
            let mut new_end = Position::new(s_end.line - 1, s_end.col);
            if move_end_position_down {
                new_end = Position::new(new_end.line + 1, 0);
            }
            self.apply_edits_atomic(&edits, make_selection(new_start, new_end))
        }
    }

    /// Duplicate the selected lines (or the current line) above or below,
    /// matching VS Code's Copy Line Up/Down commands. Returns true when the
    /// buffer changed.
    pub fn copy_lines(&mut self, down: bool) -> bool {
        let original = self.selection;
        let (start, end) = original.normalized();
        let reversed = original.anchor > original.cursor;
        let s_start = start;
        let mut s_end = end;
        if s_start.line < s_end.line && s_end.col == 0 {
            s_end = Position::new(s_end.line - 1, self.line_len(s_end.line - 1));
        }
        let mut source_text = String::new();
        for line in s_start.line..=s_end.line {
            if line > s_start.line {
                source_text.push('\n');
            }
            source_text.push_str(&self.line(line));
        }
        let block_lines = s_end.line - s_start.line + 1;
        if down {
            let insert_text = format!("{source_text}\n");
            let insert_pos = Position::new(s_start.line, 0);
            let new_start = Position::new(start.line + block_lines, start.col);
            let new_end = Position::new(end.line + block_lines, end.col);
            let selection_after = if reversed {
                Selection::between(new_end, new_start)
            } else {
                Selection::between(new_start, new_end)
            };
            let edits = [(insert_pos, insert_pos, insert_text.as_str())];
            self.apply_edits_atomic(&edits, selection_after)
        } else {
            let insert_text = format!("\n{source_text}");
            let insert_pos = Position::new(s_end.line, self.line_len(s_end.line));
            let edits = [(insert_pos, insert_pos, insert_text.as_str())];
            self.apply_edits_atomic(&edits, original)
        }
    }

    /// Sort the selected lines ascending or descending, matching VS Code's
    /// Sort Lines actions. A single-line selection applies to the whole
    /// document, and an end column of 0 excludes that trailing line. Returns
    /// true when the buffer changed.
    pub fn sort_lines(&mut self, descending: bool) -> bool {
        let original = self.selection;
        let (mut start, mut end) = original.normalized();
        let whole_document = start.line == end.line;
        if whole_document {
            let last = self.line_count().saturating_sub(1);
            start = Position::new(0, 0);
            end = Position::new(last, self.line_len(last));
        }
        let mut end_line = end.line;
        if end.col == 0 {
            end_line = end_line.saturating_sub(1);
        }
        if start.line >= end_line {
            return false;
        }

        let lines: Vec<String> = (start.line..=end_line)
            .map(|line| self.line_owned(line))
            .collect();
        let mut sorted = lines.clone();
        sorted.sort_by(|a, b| compare_sort_lines(a, b));
        if descending {
            sorted.reverse();
        }
        if sorted == lines {
            return false;
        }

        let replacement = sorted.join("\n");
        let edit_start = Position::new(start.line, 0);
        let edit_end = Position::new(end_line, self.line_len(end_line));
        let start_offset = self.offset_of(edit_start);
        let end_offset = self.offset_of(edit_end);
        let replacement_chars = replacement.chars().count();
        let map_pos = |pos: Position| -> Position {
            let offset = self.offset_of(pos);
            if offset < start_offset || offset > end_offset {
                return pos;
            }
            let mut remaining = (offset - start_offset).min(replacement_chars);
            let mut line = start.line;
            let mut col = 0;
            for ch in replacement.chars() {
                if remaining == 0 {
                    break;
                }
                if ch == '\n' {
                    line += 1;
                    col = 0;
                } else {
                    col += 1;
                }
                remaining -= 1;
            }
            Position::new(line, col)
        };
        let selection_after = if whole_document {
            Selection::between(map_pos(start), map_pos(end))
        } else {
            Selection::between(map_pos(original.anchor), map_pos(original.cursor))
        };
        let edits = [(edit_start, edit_end, replacement.as_str())];
        self.apply_edits_atomic(&edits, selection_after)
    }

    /// Join the selected lines or the current line with the following line,
    /// matching VS Code's Join Lines command (`editor.action.joinLines`).
    /// Returns true when the buffer changed.
    pub fn join_lines(&mut self) -> bool {
        let original = self.selection;
        let (start, end) = original.normalized();
        let start_line = start.line;
        let end_line = end.line;
        let line_count = self.line_count();

        let (target_end_line, target_end_col) =
            if original.is_empty() || start_line == end_line {
                if start_line + 1 < line_count {
                    (start_line + 1, self.line_len(start_line + 1))
                } else {
                    (start_line, self.line_len(start_line))
                }
            } else {
                (end_line, self.line_len(end_line))
            };

        let mut trimmed = self.line_owned(start_line);
        let mut column_delta_offset = 0usize;
        for line_idx in start_line + 1..=target_end_line {
            let line_text = self.line_owned(line_idx);
            let first_non_ws = line_text
                .char_indices()
                .find(|(_, ch)| *ch != ' ' && *ch != '\t')
                .map(|(idx, _)| idx);
            if let Some(idx) = first_non_ws {
                let mut insert_space = !trimmed.is_empty();
                if insert_space && (trimmed.ends_with(' ') || trimmed.ends_with('\t')) {
                    insert_space = false;
                    collapse_trailing_whitespace_to_space(&mut trimmed);
                }
                let line_without_indent = &line_text[idx..];
                let appended_chars = line_without_indent.chars().count();
                if insert_space {
                    trimmed.push(' ');
                }
                trimmed.push_str(line_without_indent);
                column_delta_offset = appended_chars + usize::from(insert_space);
            } else {
                column_delta_offset = 0;
            }
        }

        let trimmed_len = trimmed.chars().count();
        let selection_after = if original.is_empty() {
            let col = trimmed_len.saturating_sub(column_delta_offset);
            Selection::new(Position::new(start_line, col))
        } else if start_line == end_line {
            Selection::between(start, end)
        } else {
            let end_line_len = self.line_len(end_line) as isize;
            let end_col = (trimmed_len as isize - end_line_len + end.col as isize)
                .clamp(0, trimmed_len as isize) as usize;
            Selection::between(
                Position::new(start_line, start.col),
                Position::new(start_line, end_col),
            )
        };

        // Joining at the last line only moves the cursor to the end of that
        // line; do not mark the buffer dirty or push an empty undo entry.
        if start_line == target_end_line {
            if selection_after != self.selection {
                self.set_selection(selection_after.anchor, selection_after.cursor);
            }
            return false;
        }

        let edits = [(
            Position::new(start_line, 0),
            Position::new(target_end_line, target_end_col),
            trimmed.as_str(),
        )];
        self.apply_edits_atomic(&edits, selection_after)
    }

    /// Reverse the selected lines, matching VS Code's Reverse Lines command
    /// (`editor.action.reverseLines`). A single-line selection applies to the
    /// whole document; an empty trailing line at the end of the document is
    /// excluded from the reversal. Returns true when the buffer changed.
    pub fn reverse_lines(&mut self) -> bool {
        let original = self.selection;
        let (start, end) = original.normalized();
        let whole_document = start.line == end.line;
        let (range_start_line, mut range_end_line) = if whole_document {
            (0, self.line_count().saturating_sub(1))
        } else {
            let mut end_line = end.line;
            if start.line < end.line && end.col == 0 {
                end_line = end_line.saturating_sub(1);
            }
            (start.line, end_line)
        };

        if range_start_line >= self.line_count() {
            return false;
        }
        range_end_line = range_end_line.min(self.line_count() - 1);
        // Exclude a trailing empty line at the end of the document.
        if range_end_line + 1 == self.line_count()
            && range_start_line < range_end_line
            && self.line_len(range_end_line) == 0
        {
            range_end_line -= 1;
        }
        if range_start_line >= range_end_line {
            return false;
        }

        let update_line = |line: usize| -> usize {
            if line <= range_end_line {
                range_end_line - line + range_start_line
            } else {
                line
            }
        };
        let selection_after = Selection::between(
            Position::new(update_line(original.anchor.line), original.anchor.col),
            Position::new(update_line(original.cursor.line), original.cursor.col),
        );

        let mut lines: Vec<String> = (range_start_line..=range_end_line)
            .map(|line| self.line_owned(line))
            .collect();
        let original_text = lines.join("\n");
        lines.reverse();
        let reversed = lines.join("\n");
        if reversed == original_text {
            if selection_after != self.selection {
                self.set_selection(selection_after.anchor, selection_after.cursor);
            }
            return false;
        }
        let range_end_col = self.line_len(range_end_line);
        let edits = [(
            Position::new(range_start_line, 0),
            Position::new(range_end_line, range_end_col),
            reversed.as_str(),
        )];
        self.apply_edits_atomic(&edits, selection_after)
    }

    /// Trim trailing spaces and tabs from every line, matching VS Code's Trim
    /// Trailing Whitespace action (`editor.action.trimTrailingWhitespace`).
    /// `protected_cursors` are cursor positions whose lines keep whitespace
    /// at or after the cursor (VS Code passes these only for `reason:
    /// 'auto-save'`). When `trim_in_regexes_and_strings` is false, lines whose
    /// trailing whitespace starts inside a string or regex literal are left
    /// untouched. Returns true when the buffer changed.
    /// Remove all trailing newline characters (VS Code's
    /// `files.trimFinalNewlines` save participant). Returns true when the
    /// buffer changed.
    pub fn trim_final_newlines(&mut self) -> bool {
        let line_count = self.line_count();
        if line_count == 0 {
            return false;
        }
        let end = Position::new(line_count - 1, self.line_len(line_count - 1));
        let mut keep_line = line_count;
        for li in (0..line_count).rev() {
            if !self.line(li).is_empty() {
                keep_line = li;
                break;
            }
        }
        let keep_end = if keep_line < line_count {
            Position::new(keep_line, self.line_len(keep_line))
        } else {
            Position::default()
        };
        if keep_end == end {
            return false;
        }
        let map_pos = |pos: Position| if pos > keep_end { keep_end } else { pos };
        let selection_after = Selection::between(
            map_pos(self.selection.anchor),
            map_pos(self.selection.cursor),
        );
        self.apply_edits_atomic(&[(keep_end, end, "")], selection_after)
    }

    /// Ensure the buffer ends with a newline (VS Code's
    /// `files.insertFinalNewline` save participant). Empty buffers and buffers
    /// already ending in a line break are left unchanged.
    pub fn insert_final_newline(&mut self) -> bool {
        let char_len = self.char_len();
        if char_len == 0 {
            return false;
        }
        if matches!(self.rope.char_at(char_len - 1), Some('\n' | '\r')) {
            return false;
        }
        let line_count = self.line_count();
        let end = Position::new(
            line_count.saturating_sub(1),
            self.line_len(line_count.saturating_sub(1)),
        );
        let selection_after = Selection::between(self.selection.anchor, self.selection.cursor);
        self.apply_edits_atomic(&[(end, end, "\n")], selection_after)
    }

    pub fn trim_trailing_whitespace(
        &mut self,
        protected_cursors: &[Position],
        trim_in_regexes_and_strings: bool,
    ) -> bool {
        let line_count = self.line_count();
        let mut cursor_cols: Option<std::collections::HashMap<usize, usize>> =
            if protected_cursors.is_empty() {
                None
            } else {
                let mut map = std::collections::HashMap::new();
                for pos in protected_cursors {
                    if pos.line >= line_count {
                        continue;
                    }
                    let entry = map.entry(pos.line).or_insert(pos.col);
                    *entry = (*entry).max(pos.col);
                }
                Some(map)
            };
        let mut edits: Vec<(Position, Position, &str)> = Vec::new();
        for line_idx in 0..line_count {
            let line = self.line_owned(line_idx);
            if line.is_empty() {
                continue;
            }
            let line_len = line.chars().count();
            let trimmed_len = line.trim_end_matches([' ', '\t']).chars().count();
            if trimmed_len == line_len {
                continue;
            }
            if !trim_in_regexes_and_strings {
                let byte_col = line
                    .char_indices()
                    .nth(trimmed_len)
                    .map_or(line.len(), |(idx, _)| idx);
                let in_string = self.highlight_line_ref(line_idx).iter().any(|token| {
                    token.kind == TokenKind::String
                        && token.start <= byte_col
                        && byte_col < token.end
                });
                if in_string {
                    continue;
                }
            }
            let mut from = trimmed_len;
            if let Some(col) = cursor_cols.as_mut().and_then(|map| map.remove(&line_idx)) {
                // A cursor at the end of the line disables trimming for it;
                // otherwise whitespace up to the cursor is preserved.
                if col >= line_len {
                    continue;
                }
                from = from.max(col);
            }
            edits.push((
                Position::new(line_idx, from),
                Position::new(line_idx, line_len),
                "",
            ));
        }
        if edits.is_empty() {
            return false;
        }
        let map_pos = |pos: Position| -> Position {
            match edits.binary_search_by_key(&pos.line, |(start, _, _)| start.line) {
                Ok(idx) => Position::new(pos.line, pos.col.min(edits[idx].0.col)),
                Err(_) => pos,
            }
        };
        let selection_after = Selection::between(
            map_pos(self.selection.anchor),
            map_pos(self.selection.cursor),
        );
        self.apply_edits_atomic(&edits, selection_after)
    }

    /// Range of the usual-separator word at a collapsed cursor position,
    /// matching VS Code's `getConfiguredWordAtPosition` with default word
    /// separators.
    fn transform_word_at_position(&self, pos: Position) -> Option<(usize, usize, usize)> {
        let line_idx = pos.line.min(self.line_count().saturating_sub(1));
        let line = self.line_owned(line_idx);
        let chars: Vec<char> = line.chars().collect();
        let col = pos.col.min(chars.len());
        let find_start = |end: usize| -> usize {
            let mut start = end;
            while start > 0 && is_transform_word_char(chars[start - 1]) {
                start -= 1;
            }
            start
        };
        let (word_start, word_end) = if col > 0 && is_transform_word_char(chars[col - 1]) {
            let start = find_start(col);
            let mut end = col;
            while end < chars.len() && is_transform_word_char(chars[end]) {
                end += 1;
            }
            (start, end)
        } else if col < chars.len() && is_transform_word_char(chars[col]) {
            let start = find_start(col + 1);
            let mut end = col + 1;
            while end < chars.len() && is_transform_word_char(chars[end]) {
                end += 1;
            }
            (start, end)
        } else {
            return None;
        };
        Some((line_idx, word_start, word_end))
    }

    fn plan_transform_case(&self, state: Selection, kind: CaseTransform) -> Option<SelectionEditPlan> {
        let original = Selection::between(self.clamp_pos(state.anchor), self.clamp_pos(state.cursor));
        let (edit_start, edit_end, source_text, is_collapsed, cursor_col) =
            if let Some((start, end)) = original.range() {
                (start, end, self.slice(start, end), false, 0usize)
            } else {
                let (line, word_start, word_end) =
                    self.transform_word_at_position(original.cursor)?;
                let source = self.slice(
                    Position::new(line, word_start),
                    Position::new(line, word_end),
                );
                (
                    Position::new(line, word_start),
                    Position::new(line, word_end),
                    source,
                    true,
                    original.cursor.col,
                )
            };
        let transformed = transform_case_text(kind, &source_text);
        if transformed == source_text {
            return None;
        }
        let selection_after = if is_collapsed {
            let new_len = transformed.chars().count();
            let old_len = edit_end.col.saturating_sub(edit_start.col);
            let offset = cursor_col.saturating_sub(edit_start.col);
            let new_col = if offset >= old_len {
                edit_start.col + new_len
            } else {
                edit_start.col + offset.min(new_len)
            };
            Selection::new(Position::new(edit_start.line, new_col))
        } else {
            let new_end = Self::end_of_text(edit_start, &transformed);
            if original.anchor <= original.cursor {
                Selection::between(edit_start, new_end)
            } else {
                Selection::between(new_end, edit_start)
            }
        };
        Some(SelectionEditPlan {
            edits: vec![(edit_start, edit_end, transformed)],
            selection_after,
        })
    }

    /// Transform the selected text or the word at a collapsed cursor,
    /// matching VS Code's `editor.action.transformTo*` case actions. Returns
    /// true when the buffer changed.
    pub fn transform_case(&mut self, kind: CaseTransform) -> bool {
        let plan = self.plan_transform_case(self.selection, kind);
        self.apply_plan_single(plan)
    }

    /// Transform the selection/word under every cursor as one atomic edit.
    pub(crate) fn transform_case_multi(
        &mut self,
        states: &mut [Selection],
        kind: CaseTransform,
    ) -> bool {
        let original = states.to_vec();
        let plans: Vec<Option<SelectionEditPlan>> = original
            .iter()
            .map(|state| self.plan_transform_case(*state, kind))
            .collect();
        self.apply_selection_plans_multi(states, plans)
    }

    /// Indent the selected lines (or the current line), matching VS Code's
    /// Indent Line command. Returns true when the buffer changed.
    pub fn indent_lines(&mut self) -> bool {
        self.shift_lines(false, TAB_WIDTH, TAB_WIDTH, true, true)
    }

    /// Outdent the selected lines (or the current line), matching VS Code's
    /// Outdent Line command. Returns true when the buffer changed.
    pub fn outdent_lines(&mut self) -> bool {
        self.shift_lines(true, TAB_WIDTH, TAB_WIDTH, true, true)
    }

    fn shift_enter_action(
        &self,
        config: Option<&LanguageConfiguration>,
        previous_line: usize,
    ) -> Option<(String, usize)> {
        let before = self.line(previous_line);
        let line_before_previous = if previous_line > 0 {
            Some(self.line(previous_line - 1))
        } else {
            None
        };
        if let Some(config) = config {
            for rule in &config.on_enter_rules {
                if !rule.before_text.is_match(&before) {
                    continue;
                }
                if rule
                    .after_text
                    .as_ref()
                    .is_some_and(|re| !re.is_match(""))
                {
                    continue;
                }
                let previous_for_rule = line_before_previous
                    .as_deref()
                    .unwrap_or_default();
                if rule
                    .previous_line_text
                    .as_ref()
                    .is_some_and(|re| !re.is_match(previous_for_rule))
                {
                    continue;
                }
                let mut append_text = rule.action.append_text.clone().unwrap_or_default();
                if append_text.is_empty() {
                    if matches!(
                        rule.action.indent_action,
                        IndentAction::Indent | IndentAction::IndentOutdent
                    ) {
                        append_text.push('\t');
                    }
                } else if rule.action.indent_action == IndentAction::Indent {
                    append_text.insert(0, '\t');
                }
                return Some((append_text, rule.action.remove_text));
            }
        }
        if before.is_empty() {
            return None;
        }
        let brackets: &[(String, String)] =
            match config.and_then(|c| c.brackets.as_deref()) {
                Some(brackets) => brackets,
                None => builtin_bracket_pairs(),
            };
        if brackets
            .iter()
            .any(|(open, _)| bracket_matches_line_end(&before, open))
        {
            return Some(("\t".to_string(), 0));
        }
        None
    }

    fn compute_shift_edits(
        &self,
        lines: &[usize],
        should_indent_empty: &[bool],
        is_unshift: bool,
        tab_size: usize,
        indent_size: usize,
        insert_spaces: bool,
        use_tab_stops: bool,
    ) -> Vec<ShiftEdit> {
        let tab_size = tab_size.max(1);
        let indent_size = indent_size.max(1);
        let mut edits: Vec<ShiftEdit> = Vec::new();
        let config = self.language.language_configuration();

        if use_tab_stops {
            let mut previous_line_extra_spaces = 0usize;
            let mut previous_line: Option<usize> = None;
            for (index, &line_idx) in lines.iter().enumerate() {
                if previous_line.is_some_and(|prev| prev + 1 != line_idx) {
                    previous_line_extra_spaces = 0;
                }
                previous_line = Some(line_idx);
                let should_indent_empty_lines =
                    should_indent_empty.get(index).copied().unwrap_or(false);
                let mut extra_spaces = 0usize;
                let line_text = self.line_owned(line_idx);
                let line_len = line_text.chars().count();
                let first_non_ws = first_non_whitespace_index(&line_text);

                if is_unshift && (line_len == 0 || first_non_ws == Some(0)) {
                    previous_line_extra_spaces = 0;
                    continue;
                }
                if !should_indent_empty_lines && !is_unshift && line_len == 0 {
                    previous_line_extra_spaces = 0;
                    continue;
                }
                let mut indentation_end = first_non_ws.unwrap_or(line_len);

                if line_idx > 0 {
                    let content_start_visible = visible_column_from_column(
                        &line_text,
                        indentation_end + 1,
                        tab_size,
                    );
                    // Auto-indent text such as block-comment prefixes is not
                    // part of the indentation even though it starts with
                    // spaces. Match VS Code's enter-action adjustment.
                    if content_start_visible % indent_size != 0
                        && self.line_len(line_idx - 1) < 2048
                    {
                        if let Some((append_text, remove_text)) =
                            self.shift_enter_action(config.as_deref(), line_idx - 1)
                        {
                            extra_spaces = previous_line_extra_spaces;
                            for ch in append_text.chars() {
                                if extra_spaces >= indent_size {
                                    break;
                                }
                                if ch == ' ' {
                                    extra_spaces += 1;
                                } else {
                                    break;
                                }
                            }
                            if remove_text > 0 {
                                extra_spaces = extra_spaces.saturating_sub(remove_text);
                            }
                            for _ in 0..extra_spaces {
                                if indentation_end == 0 {
                                    break;
                                }
                                if line_text.chars().nth(indentation_end - 1) != Some(' ') {
                                    break;
                                }
                                indentation_end -= 1;
                            }
                        }
                    }
                }

                if is_unshift && indentation_end == 0 {
                    previous_line_extra_spaces = extra_spaces;
                    continue;
                }

                let desired = shifted_indent(
                    &line_text,
                    indentation_end + 1,
                    tab_size,
                    indent_size,
                    insert_spaces,
                    is_unshift,
                );
                edits.push(ShiftEdit {
                    line: line_idx,
                    end_col: indentation_end,
                    text: desired,
                });
                previous_line_extra_spaces = extra_spaces;
            }
        } else {
            let one_indent = if insert_spaces {
                " ".repeat(indent_size)
            } else {
                "\t".to_string()
            };
            for (index, &line_idx) in lines.iter().enumerate() {
                let should_indent_empty_lines =
                    should_indent_empty.get(index).copied().unwrap_or(false);
                let line_text = self.line_owned(line_idx);
                let line_len = line_text.chars().count();
                let first_non_ws = first_non_whitespace_index(&line_text);

                if is_unshift && (line_len == 0 || first_non_ws == Some(0)) {
                    continue;
                }
                if !should_indent_empty_lines && !is_unshift && line_len == 0 {
                    continue;
                }
                let indentation_end = first_non_ws.unwrap_or(line_len);
                if is_unshift && indentation_end == 0 {
                    continue;
                }

                if is_unshift {
                    let mut remove = indentation_end.min(indent_size);
                    for (idx, ch) in line_text.chars().take(remove).enumerate() {
                        if ch == '\t' {
                            remove = idx + 1;
                            break;
                        }
                    }
                    edits.push(ShiftEdit {
                        line: line_idx,
                        end_col: remove,
                        text: String::new(),
                    });
                } else {
                    edits.push(ShiftEdit {
                        line: line_idx,
                        end_col: 0,
                        text: one_indent.clone(),
                    });
                }
            }
        }
        edits
    }

    fn shift_prefix(edits: &[ShiftEdit]) -> Vec<isize> {
        let mut prefix = Vec::with_capacity(edits.len() + 1);
        prefix.push(0isize);
        for edit in edits {
            let delta = edit.text.chars().count() as isize - edit.end_col as isize;
            prefix.push(prefix.last().copied().unwrap_or(0) + delta);
        }
        prefix
    }

    /// Map one selection through a set of line-shift edits using the same
    /// marker tracking and start-stays-put rules as the single-selection
    /// command.
    fn map_shift_selection(
        &self,
        original: Selection,
        edits: &[ShiftEdit],
        prefix: &[isize],
        is_unshift: bool,
        use_tab_stops: bool,
    ) -> Selection {
        let (selection_start, selection_end) = original.normalized();
        let selection_start = self.clamp_pos(selection_start);
        let selection_end = self.clamp_pos(selection_end);
        let last_line = self.line_count().saturating_sub(1);
        let start_line = selection_start.line.min(last_line);
        let use_last_edit_range = if original.is_empty() {
            if use_tab_stops {
                self.line(start_line).chars().all(|ch| ch.is_whitespace())
            } else {
                !is_unshift && self.line_len(start_line) == 0
            }
        } else {
            false
        };
        let selection_start_stays_put = if original.is_empty() {
            false
        } else if let Ok(idx) = edits.binary_search_by_key(&start_line, |edit| edit.line) {
            let edit = &edits[idx];
            if use_tab_stops {
                selection_start.col <= edit.end_col
            } else {
                !is_unshift && selection_start.col == 0
            }
        } else {
            false
        };

        let original_is_empty = original.is_empty();
        let mut node_start =
            self.rope.line_start(selection_start.line) + selection_start.col;
        let mut node_end = self.rope.line_start(selection_end.line) + selection_end.col;
        let (start_stick, end_stick) = if original_is_empty {
            if selection_start.col == self.line_len(selection_start.line) {
                (true, true)
            } else {
                (false, false)
            }
        } else {
            (false, true)
        };
        // VS Code applies operations in descending offset order, so each
        // operation's original offset is valid in the buffer state it sees.
        for edit in edits.iter().rev() {
            let start = self.rope.line_start(edit.line);
            let end = start + edit.end_col;
            let text_len = edit.text.chars().count();
            accept_tracked_edit(
                &mut node_start,
                &mut node_end,
                start,
                end,
                text_len,
                start_stick,
                end_stick,
            );
        }

        let delta_before_line = |line: usize| -> isize {
            let idx = edits.partition_point(|edit| edit.line < line);
            prefix[idx]
        };
        let final_line_start = |line: usize| -> usize {
            (self.rope.line_start(line) as isize + delta_before_line(line)).max(0)
                as usize
        };
        let final_line_len = |line: usize| -> usize {
            let base = self.line_len(line) as isize;
            if let Ok(idx) = edits.binary_search_by_key(&line, |edit| edit.line) {
                let edit = &edits[idx];
                (base - edit.end_col as isize + edit.text.chars().count() as isize)
                    .max(0) as usize
            } else {
                base.max(0) as usize
            }
        };
        let offset_to_position = |offset: usize| -> Position {
            let mut lo = 0usize;
            let mut hi = self.line_count();
            while lo + 1 < hi {
                let mid = (lo + hi) / 2;
                if final_line_start(mid) <= offset {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let line_start = final_line_start(lo);
            let col = offset
                .saturating_sub(line_start)
                .min(final_line_len(lo));
            Position::new(lo, col)
        };
        let range_start = offset_to_position(node_start);
        let range_end = offset_to_position(node_end);
        let reversed = original.anchor > original.cursor;
        let mut result = if reversed {
            Selection::between(range_end, range_start)
        } else {
            Selection::between(range_start, range_end)
        };
        if selection_start_stays_put {
            let (result_start, result_end) = result.normalized();
            if result_start.col > selection_start.col {
                let new_start = Position::new(result_start.line, selection_start.col);
                result = if result.anchor <= result.cursor {
                    Selection::between(new_start, result_end)
                } else {
                    Selection::between(result_end, new_start)
                };
            }
        }
        if use_last_edit_range {
            if let Ok(idx) = edits.binary_search_by_key(&start_line, |edit| edit.line) {
                let edit = &edits[idx];
                return Selection::new(Position::new(
                    edit.line,
                    edit.text.chars().count(),
                ));
            }
        }
        result
    }

    /// Map a selection through a batch of disjoint edits using VS Code's
    /// tracked-range stickiness. `edits` are `(start_offset, end_offset,
    /// inserted_char_len)` in the document before the edits, sorted
    /// left-to-right. Returns normalized `(start, end)` char offsets in the
    /// document after the edits.
    fn track_selection_offsets(
        &self,
        selection: Selection,
        edits: &[(usize, usize, usize)],
    ) -> (usize, usize) {
        let (start, end) = selection.normalized();
        let start = self.clamp_pos(start);
        let end = self.clamp_pos(end);
        let mut node_start = self.offset_of(start);
        let mut node_end = self.offset_of(end);
        let (start_stick, end_stick) = if selection.is_empty() {
            if start.col == self.line_len(start.line) {
                (true, true)
            } else {
                (false, false)
            }
        } else {
            (false, true)
        };
        for &(edit_start, edit_end, text_len) in edits.iter().rev() {
            accept_tracked_edit(
                &mut node_start,
                &mut node_end,
                edit_start,
                edit_end,
                text_len,
                start_stick,
                end_stick,
            );
        }
        (node_start, node_end)
    }

    fn shift_refs(edits: &[ShiftEdit]) -> Vec<(Position, Position, &str)> {
        edits
            .iter()
            .map(|edit| {
                (
                    Position::new(edit.line, 0),
                    Position::new(edit.line, edit.end_col),
                    edit.text.as_str(),
                )
            })
            .collect()
    }

    fn shift_lines(
        &mut self,
        is_unshift: bool,
        tab_size: usize,
        indent_size: usize,
        insert_spaces: bool,
        use_tab_stops: bool,
    ) -> bool {
        let tab_size = tab_size.max(1);
        let indent_size = indent_size.max(1);
        let original = self.selection;
        let (selection_start, selection_end) = original.normalized();
        let selection_start = self.clamp_pos(selection_start);
        let selection_end = self.clamp_pos(selection_end);
        let last_line = self.line_count().saturating_sub(1);
        let start_line = selection_start.line.min(last_line);
        let mut end_line = selection_end.line.min(last_line);
        if selection_end.col == 0 && start_line != end_line {
            end_line -= 1;
        }
        let lines: Vec<usize> = (start_line..=end_line).collect();
        let should_indent_empty = vec![start_line == end_line; lines.len()];
        let edits = self.compute_shift_edits(
            &lines,
            &should_indent_empty,
            is_unshift,
            tab_size,
            indent_size,
            insert_spaces,
            use_tab_stops,
        );
        if edits.is_empty() {
            return false;
        }
        let prefix = Self::shift_prefix(&edits);
        let selection_after = self.map_shift_selection(
            original,
            &edits,
            &prefix,
            is_unshift,
            use_tab_stops,
        );
        let refs = Self::shift_refs(&edits);
        self.apply_edits_atomic(&refs, selection_after)
    }

    /// Shift the lines covered by every selection/cursor as one atomic edit.
    /// `states[0]` is the primary selection; all states are updated in place.
    pub(crate) fn shift_lines_multi(
        &mut self,
        states: &mut [Selection],
        is_unshift: bool,
        tab_size: usize,
        indent_size: usize,
        insert_spaces: bool,
        use_tab_stops: bool,
    ) -> bool {
        if states.is_empty() {
            return false;
        }
        let tab_size = tab_size.max(1);
        let indent_size = indent_size.max(1);
        let last_line = self.line_count().saturating_sub(1);
        let mut line_flags: Vec<(usize, bool)> = Vec::new();
        for state in states.iter() {
            let (start, end) = state.normalized();
            let start = self.clamp_pos(start);
            let end = self.clamp_pos(end);
            let start_line = start.line.min(last_line);
            let mut end_line = end.line.min(last_line);
            if end.col == 0 && start_line != end_line {
                end_line -= 1;
            }
            let indent_empty = start_line == end_line;
            for line in start_line..=end_line {
                line_flags.push((line, indent_empty));
            }
        }
        line_flags.sort_by_key(|(line, _)| *line);
        let mut lines: Vec<usize> = Vec::with_capacity(line_flags.len());
        let mut should_indent_empty: Vec<bool> = Vec::with_capacity(line_flags.len());
        for (line, flag) in line_flags {
            if lines.last() == Some(&line) {
                if let Some(last) = should_indent_empty.last_mut() {
                    *last |= flag;
                }
            } else {
                lines.push(line);
                should_indent_empty.push(flag);
            }
        }
        let edits = self.compute_shift_edits(
            &lines,
            &should_indent_empty,
            is_unshift,
            tab_size,
            indent_size,
            insert_spaces,
            use_tab_stops,
        );
        if edits.is_empty() {
            return false;
        }
        let prefix = Self::shift_prefix(&edits);
        let mapped: Vec<Selection> = states
            .iter()
            .map(|state| {
                self.map_shift_selection(
                    *state,
                    &edits,
                    &prefix,
                    is_unshift,
                    use_tab_stops,
                )
            })
            .collect();
        let refs = Self::shift_refs(&edits);
        if !self.apply_edits_atomic(&refs, mapped[0]) {
            return false;
        }
        for (state, result) in states.iter_mut().zip(mapped) {
            *state = result;
        }
        true
    }

    /// Remove duplicate lines in the selected line range. A single-line
    /// selection (including a collapsed cursor) applies to the whole document,
    /// matching VS Code's Delete Duplicate Lines command. Returns true when
    /// the buffer changed.
    pub fn delete_duplicate_lines(&mut self) -> bool {
        if self.line_count() == 1 && self.line_len(0) == 0 {
            return false;
        }
        let original = self.selection;
        let (start, end) = original.normalized();
        let whole_document = start.line == end.line;
        let (first, last) = if whole_document {
            (0, self.line_count() - 1)
        } else {
            (start.line, end.line.min(self.line_count() - 1))
        };

        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut kept: Vec<String> = Vec::new();
        let mut changed = false;
        for line in first..=last {
            let text = self.line_owned(line);
            if seen.insert(text.clone()) {
                kept.push(text);
            } else {
                changed = true;
            }
        }
        if !changed {
            return false;
        }

        let replacement = kept.join("\n");
        let replace_end = Position::new(last, self.line_len(last));
        let selection_after = if whole_document {
            original
        } else {
            let last_len = kept.last().map_or(0, |line| line.chars().count());
            Selection::between(
                Position::new(first, 0),
                Position::new(first + kept.len().saturating_sub(1), last_len),
            )
        };
        let edits = [(
            Position::new(first, 0),
            replace_end,
            replacement.as_str(),
        )];
        self.apply_edits_atomic(&edits, selection_after)
    }

    /// Apply disjoint edits as a single undo entry. `edits` must be ordered
    /// left-to-right by start position and non-overlapping.
    pub(crate) fn apply_edits_atomic(
        &mut self,
        edits: &[(Position, Position, &str)],
        selection_after: Selection,
    ) -> bool {
        let Some(first) = edits.first() else {
            return false;
        };
        let mut prev_end = self.clamp_pos(first.1).max(self.clamp_pos(first.0));
        for (start, end, _) in edits.iter().skip(1) {
            let start = self.clamp_pos(*start);
            let end = self.clamp_pos(*end).max(start);
            if start < prev_end {
                return false;
            }
            prev_end = end;
        }
        self.snippet = None;
        self.linked_edit = None;
        let before = self.selection;
        let before_rev = self.revision;
        let after_rev = self.next_revision;
        self.next_revision = self.next_revision.wrapping_add(1);
        self.revision = after_rev;
        self.redo.clear();
        let mut undo_edits = Vec::with_capacity(edits.len());
        // Apply right-to-left so earlier edit coordinates stay valid.
        for (start, end, text) in edits.iter().rev() {
            let (start, end) = self.clamp_range(*start, *end);
            let old_text = self.replace_span_valid(start, end, text);
            undo_edits.push(UndoEdit {
                start,
                old_text,
                new_text: (*text).to_string(),
            });
        }
        let after = Selection::between(
            self.clamp_pos(selection_after.anchor),
            self.clamp_pos(selection_after.cursor),
        );
        self.undo.push(UndoEntry {
            edits: undo_edits,
            before,
            after,
            coalesce: Coalesce::None,
            before_rev,
            after_rev,
        });
        if self.undo.len() > 2000 {
            self.undo.remove(0);
        }
        self.selection = after;
        self.refresh_dirty();
        self.goal_col = None;
        true
    }

    /// Apply disjoint edits as one undo entry, then compute one or more
    /// selections from the post-edit document. The first mapped selection
    /// becomes the document selection and the undo entry's redo selection.
    fn apply_edits_atomic_mapped<F>(
        &mut self,
        edits: &[(Position, Position, &str)],
        map: F,
    ) -> Option<Vec<Selection>>
    where
        F: FnOnce(&TextDocument) -> Vec<Selection>,
    {
        if !self.apply_edits_atomic(edits, Selection::default()) {
            return None;
        }
        let selections = map(&*self);
        if let Some(primary) = selections.first().copied() {
            self.selection = primary;
            if let Some(entry) = self.undo.last_mut() {
                entry.after = primary;
            }
        }
        Some(selections)
    }

    fn planned_edits_ordered(&self, edits: &[(Position, Position, String)]) -> bool {
        let Some(first) = edits.first() else {
            return false;
        };
        let mut prev_end = self.clamp_pos(first.1).max(self.clamp_pos(first.0));
        for (start, end, _) in edits.iter().skip(1) {
            let start = self.clamp_pos(*start);
            let end = self.clamp_pos(*end).max(start);
            if start < prev_end {
                return false;
            }
            prev_end = end;
        }
        true
    }

    /// Apply per-selection edit plans computed on the current document as one
    /// atomic undo step. Identical plans share one edit so a shared word or
    /// line is never transformed twice; overlapping single-range deletions
    /// merge into their union, other partially overlapping plans are skipped,
    /// and skipped selections are tracked through the applied edits.
    fn apply_selection_plans_multi(
        &mut self,
        states: &mut [Selection],
        mut plans: Vec<Option<SelectionEditPlan>>,
    ) -> bool {
        if states.is_empty() {
            return false;
        }
        merge_overlapping_deletion_plans(&mut plans);
        let original: Vec<Selection> = states
            .iter()
            .map(|state| {
                Selection::between(self.clamp_pos(state.anchor), self.clamp_pos(state.cursor))
            })
            .collect();
        struct PlanGroup {
            edits: Vec<(Position, Position, String)>,
            results: Vec<(usize, Selection)>,
            region_start: Position,
            region_end: Position,
        }
        let mut groups: Vec<PlanGroup> = Vec::new();
        for (index, plan) in plans.into_iter().enumerate() {
            let Some(plan) = plan else { continue };
            if !self.planned_edits_ordered(&plan.edits) {
                continue;
            }
            let region_start = plan.edits.iter().map(|edit| edit.0).min().unwrap();
            let region_end = plan.edits.iter().map(|edit| edit.1).max().unwrap();
            if let Some(group) = groups.iter_mut().find(|group| group.edits == plan.edits) {
                group.results.push((index, plan.selection_after));
                continue;
            }
            let overlaps = groups.iter().any(|group| {
                plan_regions_overlap(
                    group.region_start,
                    group.region_end,
                    region_start,
                    region_end,
                ) || plan_edits_overlap(&group.edits, &plan.edits)
            });
            if overlaps {
                continue;
            }
            groups.push(PlanGroup {
                edits: plan.edits,
                results: vec![(index, plan.selection_after)],
                region_start,
                region_end,
            });
        }
        if groups.is_empty() {
            return false;
        }
        // Apply from the end of the document backward so earlier plan
        // coordinates remain valid. A point insertion at the same start as a
        // replacement must come first so reverse application inserts after
        // the replacement instead of having it deleted by the replacement.
        groups.sort_by(|a, b| {
            a.region_start.cmp(&b.region_start).then_with(|| {
                let a_point = a.region_start == a.region_end;
                let b_point = b.region_start == b.region_end;
                match (a_point, b_point) {
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    _ => std::cmp::Ordering::Equal,
                }
            })
        });
        let mut all_spans: Vec<(usize, usize, usize)> = Vec::new();
        for group in &groups {
            for (start, end, text) in &group.edits {
                all_spans.push((
                    self.offset_of(*start),
                    self.offset_of(*end),
                    text.chars().count(),
                ));
            }
        }
        all_spans.sort_by_key(|&(start, end, _)| (start, end));
        let original_offsets: Vec<(usize, usize)> = original
            .iter()
            .map(|state| (self.offset_of(state.anchor), self.offset_of(state.cursor)))
            .collect();
        let mut results: Vec<Option<Selection>> = vec![None; states.len()];
        let mut recorded: Vec<usize> = Vec::new();
        for group in groups.iter().rev() {
            for &index in &recorded {
                if let Some(selection) = results[index].as_mut() {
                    for (start, end, text) in group.edits.iter().rev() {
                        shift_recorded_position_through_edit(
                            &mut selection.anchor,
                            *start,
                            *end,
                            text,
                        );
                        shift_recorded_position_through_edit(
                            &mut selection.cursor,
                            *start,
                            *end,
                            text,
                        );
                    }
                }
            }
            for &(index, selection) in &group.results {
                results[index] = Some(selection);
            }
            for &(index, _) in &group.results {
                if !recorded.contains(&index) {
                    recorded.push(index);
                }
            }
        }
        for (index, result) in results.iter_mut().enumerate() {
            if result.is_some() {
                continue;
            }
            let (anchor_offset, cursor_offset) = original_offsets[index];
            let anchor =
                self.position_of_offset(map_offset_through_edits(anchor_offset, &all_spans));
            let cursor =
                self.position_of_offset(map_offset_through_edits(cursor_offset, &all_spans));
            *result = Some(Selection::between(anchor, cursor));
        }
        let final_results: Vec<Selection> = results.into_iter().map(Option::unwrap).collect();
        let primary = final_results[0];
        let combined: Vec<(Position, Position, &str)> = groups
            .iter()
            .flat_map(|group| {
                group
                    .edits
                    .iter()
                    .map(|(start, end, text)| (*start, *end, text.as_str()))
            })
            .collect();
        if !self.apply_edits_atomic(&combined, primary) {
            return false;
        }
        for (state, result) in states.iter_mut().zip(final_results) {
            *state = result;
        }
        self.selection = Selection::between(primary.anchor, primary.cursor);
        true
    }

    fn apply_plan_single(&mut self, plan: Option<SelectionEditPlan>) -> bool {
        let Some(plan) = plan else {
            return false;
        };
        if plan.edits.is_empty() {
            return false;
        }
        let edits: Vec<(Position, Position, &str)> = plan
            .edits
            .iter()
            .map(|(start, end, text)| (*start, *end, text.as_str()))
            .collect();
        self.apply_edits_atomic(&edits, plan.selection_after)
    }

    /// Delete the lines touched by every selection as one atomic edit,
    /// matching VS Code's Delete Line action: adjacent/overlapping ranges
    /// merge, a multi-line selection ending at column 0 excludes its last
    /// line, deleting the last line removes the preceding newline, and one
    /// point cursor remains per merged range.
    pub(crate) fn delete_lines_multi(&mut self, states: &mut Vec<Selection>) -> bool {
        if states.is_empty() {
            return false;
        }
        let line_count = self.line_count();
        if line_count == 1 && self.line_len(0) == 0 {
            return false;
        }
        let last_line = line_count.saturating_sub(1);

        struct Op {
            start: usize,
            end: usize,
            col: usize,
            order: usize,
            primary: bool,
        }
        let mut ops: Vec<Op> = Vec::with_capacity(states.len());
        for (index, state) in states.iter().enumerate() {
            let (start, end) = state.normalized();
            let start = self.clamp_pos(start);
            let end = self.clamp_pos(end);
            let start_line = start.line.min(last_line);
            let mut end_line = end.line.min(last_line);
            if start_line < end_line && end.col == 0 {
                end_line = end_line.saturating_sub(1).max(start_line);
            }
            ops.push(Op {
                start: start_line,
                end: end_line.max(start_line),
                col: state.cursor.col,
                order: index,
                primary: index == 0,
            });
        }
        ops.sort_by_key(|op| (op.start, op.end, op.order));
        let mut merged: Vec<Op> = Vec::with_capacity(ops.len());
        for op in ops {
            if let Some(prev) = merged.last_mut() {
                if prev.end + 1 >= op.start {
                    prev.end = prev.end.max(op.end);
                    prev.primary |= op.primary;
                    continue;
                }
            }
            merged.push(op);
        }

        let mut edits: Vec<(Position, Position, String)> = Vec::with_capacity(merged.len());
        let mut targets: Vec<(usize, usize, bool)> = Vec::with_capacity(merged.len());
        let mut lines_deleted = 0usize;
        for op in &merged {
            let mut edit_start_line = op.start;
            let mut edit_end_line = op.end;
            let edit_start_col;
            let edit_end_col;
            if edit_end_line < last_line {
                edit_end_line += 1;
                edit_start_col = 0;
                edit_end_col = 0;
            } else if edit_start_line > 0 {
                edit_start_line -= 1;
                edit_start_col = self.line_len(edit_start_line);
                edit_end_col = self.line_len(edit_end_line);
            } else {
                edit_start_col = 0;
                edit_end_col = self.line_len(edit_end_line);
            }
            edits.push((
                Position::new(edit_start_line, edit_start_col),
                Position::new(edit_end_line, edit_end_col),
                String::new(),
            ));
            let cursor_line = edit_start_line.saturating_sub(lines_deleted);
            targets.push((cursor_line, op.col, op.primary));
            lines_deleted += op.end - op.start + 1;
        }
        let primary_index = targets.iter().position(|t| t.2).unwrap_or(0);
        let refs: Vec<(Position, Position, &str)> = edits
            .iter()
            .map(|(start, end, text)| (*start, *end, text.as_str()))
            .collect();
        let mapped = self.apply_edits_atomic_mapped(&refs, |doc| {
            let mut results: Vec<Selection> = targets
                .iter()
                .map(|&(line, col, _)| {
                    let line = line.min(doc.line_count().saturating_sub(1));
                    let col = col.min(doc.line_len(line));
                    Selection::new(Position::new(line, col))
                })
                .collect();
            if primary_index > 0 && primary_index < results.len() {
                let primary = results.remove(primary_index);
                results.insert(0, primary);
            }
            results
        });
        let Some(mapped) = mapped else {
            return false;
        };
        *states = mapped;
        true
    }

    /// Move the lines touched by every selection one line up or down as one
    /// atomic edit, mirroring VS Code's per-selection MoveLinesCommand
    /// combined into a single command execution.
    pub(crate) fn move_lines_multi(&mut self, states: &mut [Selection], down: bool) -> bool {
        if states.is_empty() {
            return false;
        }
        let line_count = self.line_count();
        if line_count == 0 {
            return false;
        }
        let last_line = line_count - 1;

        struct Tracked {
            selection: Selection,
            reversed: bool,
            move_end_down: bool,
        }
        let mut edits: Vec<(Position, Position, String)> = Vec::new();
        let mut tracked: Vec<Tracked> = Vec::with_capacity(states.len());

        for state in states.iter() {
            let original =
                Selection::between(self.clamp_pos(state.anchor), self.clamp_pos(state.cursor));
            let (orig_start, orig_end) = original.normalized();
            let reversed = original.anchor > original.cursor;
            if (down && orig_end.line >= last_line) || (!down && orig_start.line == 0) {
                tracked.push(Tracked {
                    selection: original,
                    reversed,
                    move_end_down: false,
                });
                continue;
            }
            let start = orig_start;
            let mut end = orig_end;
            let mut move_end_down = false;
            if start.line < end.line && end.col == 0 {
                move_end_down = true;
                end = Position::new(end.line - 1, self.line_len(end.line - 1));
            }
            if start.line == end.line && self.line_len(start.line) == 0 {
                let line = start.line;
                let other = if down { line + 1 } else { line - 1 };
                if self.line_len(other) == 0 {
                    tracked.push(Tracked {
                        selection: original,
                        reversed,
                        move_end_down: false,
                    });
                    continue;
                }
                let other_text = self.line_owned(other);
                let other_len = other_text.chars().count();
                if down {
                    edits.push((
                        Position::new(line, 0),
                        Position::new(line, 0),
                        other_text,
                    ));
                    edits.push((
                        Position::new(other, 0),
                        Position::new(other, other_len),
                        String::new(),
                    ));
                } else {
                    edits.push((
                        Position::new(other, 0),
                        Position::new(other, other_len),
                        String::new(),
                    ));
                    edits.push((
                        Position::new(line, 0),
                        Position::new(line, 0),
                        other_text,
                    ));
                }
                tracked.push(Tracked {
                    selection: Selection::new(Position::new(other, 0)),
                    reversed: false,
                    move_end_down,
                });
                continue;
            }
            if down {
                let moving_line = end.line + 1;
                let mut insert_text = self.line_owned(moving_line);
                insert_text.push('\n');
                edits.push((
                    Position::new(start.line, 0),
                    Position::new(start.line, 0),
                    insert_text,
                ));
                edits.push((
                    Position::new(end.line, self.line_len(end.line)),
                    Position::new(moving_line, self.line_len(moving_line)),
                    String::new(),
                ));
            } else {
                let moving_line = start.line - 1;
                let mut insert_text = String::with_capacity(self.line_len(moving_line) + 1);
                insert_text.push('\n');
                insert_text.push_str(&self.line(moving_line));
                edits.push((
                    Position::new(moving_line, 0),
                    Position::new(moving_line + 1, 0),
                    String::new(),
                ));
                edits.push((
                    Position::new(end.line, self.line_len(end.line)),
                    Position::new(end.line, self.line_len(end.line)),
                    insert_text,
                ));
            }
            let effective = if reversed {
                Selection::between(end, start)
            } else {
                Selection::between(start, end)
            };
            tracked.push(Tracked {
                selection: effective,
                reversed,
                move_end_down,
            });
        }

        if edits.is_empty() {
            return false;
        }
        edits.sort_by_key(|(start, end, _)| (*start, *end));
        let edit_offsets: Vec<(usize, usize, usize)> = edits
            .iter()
            .map(|(start, end, text)| {
                (
                    self.offset_of(*start),
                    self.offset_of(*end),
                    text.chars().count(),
                )
            })
            .collect();
        let mapped_offsets: Vec<(usize, usize)> = tracked
            .iter()
            .map(|t| self.track_selection_offsets(t.selection, &edit_offsets))
            .collect();
        let refs: Vec<(Position, Position, &str)> = edits
            .iter()
            .map(|(start, end, text)| (*start, *end, text.as_str()))
            .collect();
        let mapped = self.apply_edits_atomic_mapped(&refs, |doc| {
            tracked
                .iter()
                .zip(mapped_offsets.iter())
                .map(|(t, &(start_off, end_off))| {
                    let mut start_pos = doc.clamp_pos(doc.position_of_offset(start_off));
                    let mut end_pos = doc.clamp_pos(doc.position_of_offset(end_off));
                    if t.move_end_down {
                        let line = (end_pos.line + 1).min(doc.line_count().saturating_sub(1));
                        end_pos = Position::new(line, 0);
                    }
                    if start_pos > end_pos {
                        std::mem::swap(&mut start_pos, &mut end_pos);
                    }
                    if t.reversed {
                        Selection::between(end_pos, start_pos)
                    } else {
                        Selection::between(start_pos, end_pos)
                    }
                })
                .collect()
        });
        let Some(mapped) = mapped else {
            return false;
        };
        for (state, result) in states.iter_mut().zip(mapped) {
            *state = result;
        }
        true
    }

    /// Duplicate the selected lines above or below every selection as one
    /// atomic edit, matching VS Code's multi-selection Copy Lines action.
    pub(crate) fn copy_lines_multi(&mut self, states: &mut [Selection], down: bool) -> bool {
        if states.is_empty() {
            return false;
        }
        let clamped: Vec<Selection> = states
            .iter()
            .map(|s| Selection::between(self.clamp_pos(s.anchor), self.clamp_pos(s.cursor)))
            .collect();
        let mut order: Vec<usize> = (0..clamped.len()).collect();
        order.sort_by_key(|&i| {
            let (start, end) = clamped[i].normalized();
            (start, end, i)
        });
        let mut ignore = vec![false; clamped.len()];
        if order.len() > 1 {
            let mut prev = order[0];
            for &curr in &order[1..] {
                let prev_end = clamped[prev].normalized().1.line;
                let curr_start = clamped[curr].normalized().0.line;
                if prev_end == curr_start {
                    if prev < curr {
                        ignore[curr] = true;
                    } else {
                        ignore[prev] = true;
                        prev = curr;
                    }
                }
            }
        }

        struct Meta {
            track: Selection,
            reversed: bool,
            start_delta: usize,
            end_delta: usize,
        }
        let mut metas: Vec<Meta> = Vec::with_capacity(clamped.len());
        let mut edits: Vec<(Position, Position, String)> = Vec::new();
        for (index, &state) in clamped.iter().enumerate() {
            let (start, end) = state.normalized();
            let reversed = state.anchor > state.cursor;
            let mut effective_end = end;
            let mut end_delta = 0usize;
            let mut start_delta = 0usize;
            if start.line < end.line && end.col == 0 {
                end_delta = 1;
                effective_end = Position::new(end.line - 1, self.line_len(end.line - 1));
            }
            let mut source_text = String::new();
            for line in start.line..=effective_end.line {
                if line > start.line {
                    source_text.push('\n');
                }
                source_text.push_str(&self.line(line));
            }
            if source_text.is_empty() && down {
                start_delta = 1;
                end_delta = 1;
            }
            if !ignore[index] {
                if down {
                    let mut insert = String::with_capacity(source_text.len() + 1);
                    insert.push_str(&source_text);
                    insert.push('\n');
                    edits.push((
                        Position::new(start.line, 0),
                        Position::new(start.line, 0),
                        insert,
                    ));
                } else {
                    let mut insert = String::with_capacity(source_text.len() + 1);
                    insert.push('\n');
                    insert.push_str(&source_text);
                    edits.push((
                        Position::new(effective_end.line, self.line_len(effective_end.line)),
                        Position::new(effective_end.line, self.line_len(effective_end.line)),
                        insert,
                    ));
                }
            }
            let track = if reversed {
                Selection::between(effective_end, start)
            } else {
                Selection::between(start, effective_end)
            };
            metas.push(Meta {
                track,
                reversed,
                start_delta,
                end_delta,
            });
        }
        if edits.is_empty() {
            return false;
        }
        edits.sort_by_key(|(start, end, _)| (*start, *end));
        let edit_offsets: Vec<(usize, usize, usize)> = edits
            .iter()
            .map(|(start, end, text)| {
                (
                    self.offset_of(*start),
                    self.offset_of(*end),
                    text.chars().count(),
                )
            })
            .collect();
        let mapped_offsets: Vec<(usize, usize)> = metas
            .iter()
            .map(|m| self.track_selection_offsets(m.track, &edit_offsets))
            .collect();
        let refs: Vec<(Position, Position, &str)> = edits
            .iter()
            .map(|(start, end, text)| (*start, *end, text.as_str()))
            .collect();
        let mapped = self.apply_edits_atomic_mapped(&refs, |doc| {
            metas
                .iter()
                .zip(mapped_offsets.iter())
                .map(|(meta, &(start_off, end_off))| {
                    let mut start_pos = doc.clamp_pos(doc.position_of_offset(start_off));
                    let mut end_pos = doc.clamp_pos(doc.position_of_offset(end_off));
                    if start_pos > end_pos {
                        std::mem::swap(&mut start_pos, &mut end_pos);
                    }
                    if meta.start_delta != 0 || meta.end_delta != 0 {
                        if meta.start_delta != 0 {
                            let line = (start_pos.line + meta.start_delta)
                                .min(doc.line_count().saturating_sub(1));
                            start_pos = Position::new(line, 0);
                        }
                        if meta.end_delta != 0 {
                            let line = (end_pos.line + meta.end_delta)
                                .min(doc.line_count().saturating_sub(1));
                            end_pos = Position::new(line, 0);
                        }
                    }
                    if meta.reversed {
                        Selection::between(end_pos, start_pos)
                    } else {
                        Selection::between(start_pos, end_pos)
                    }
                })
                .collect()
        });
        let Some(mapped) = mapped else {
            return false;
        };
        for (state, result) in states.iter_mut().zip(mapped) {
            *state = result;
        }
        true
    }

    pub fn insert_newline(&mut self) {
        let (s, e) = match self.selected_range() {
            Some(r) => r,
            None => {
                let c = self.cursor();
                (c, c)
            }
        };
        let (text, cursor) = self.newline_edit_for(s);
        self.commit(s, e, &text, Selection::new(cursor), Coalesce::None);
    }

    fn plan_insert_line(&self, state: Selection, above: bool) -> SelectionEditPlan {
        let cursor = self.clamp_pos(state.cursor);
        let line = cursor.line;
        if above && line == 0 {
            return SelectionEditPlan {
                edits: vec![(
                    Position::new(0, 0),
                    Position::new(0, 0),
                    "\n".to_string(),
                )],
                selection_after: Selection::new(Position::new(0, 0)),
            };
        }
        let target = if above {
            Position::new(line - 1, self.line_len(line - 1))
        } else {
            Position::new(line, self.line_len(line))
        };
        let (text, cursor) = self.newline_edit_for(target);
        SelectionEditPlan {
            edits: vec![(target, target, text)],
            selection_after: Selection::new(cursor),
        }
    }

    fn insert_line_single(&mut self, above: bool) -> bool {
        let plan = self.plan_insert_line(self.selection, above);
        self.apply_plan_single(Some(plan))
    }

    pub(crate) fn insert_line_multi(&mut self, states: &mut [Selection], above: bool) -> bool {
        let original = states.to_vec();
        let plans: Vec<Option<SelectionEditPlan>> = original
            .iter()
            .map(|state| Some(self.plan_insert_line(*state, above)))
            .collect();
        self.apply_selection_plans_multi(states, plans)
    }

    /// Insert a line above the cursor line, matching VS Code's Insert Line
    /// Above command (`editor.action.insertLineBefore`). On the first line a
    /// bare newline is inserted at the top; otherwise the new line inherits
    /// the auto-indent rules of the previous line.
    pub fn insert_line_above(&mut self) -> bool {
        self.insert_line_single(true)
    }

    /// Insert a line below the cursor line, matching VS Code's Insert Line
    /// Below command (`editor.action.insertLineAfter`).
    pub fn insert_line_below(&mut self) -> bool {
        self.insert_line_single(false)
    }

    /// Compute the auto-indented newline replacement and resulting cursor for
    /// an insert at `s`. Shared by Enter and Insert Line Above/Below so the
    /// language indentation rules stay identical.
    fn newline_edit_for(&self, s: Position) -> (String, Position) {
        let config = self.language.language_configuration();
        let on_enter_rules = config
            .as_ref()
            .map(|cfg| cfg.on_enter_rules.as_slice())
            .unwrap_or(&[]);
        let indentation_rules = config.as_ref().and_then(|c| {
            c.indentation_rules.as_ref().filter(|rules| {
                rules.increase_indent.is_some()
                    || rules.decrease_indent.is_some()
                    || rules.indent_next_line.is_some()
                    || rules.unindented_line.is_some()
            })
        });
        let line_len = self.line_len(s.line);
        let line_start = self.rope.line_start(s.line);
        let mut leading = String::new();
        for col in 0..line_len {
            match self.rope.char_at(line_start + col) {
                Some(ch) if ch == ' ' || ch == '\t' => leading.push(ch),
                _ => break,
            }
        }
        // Full-line strings are only needed by regex-based rules.
        let line = if !on_enter_rules.is_empty() || indentation_rules.is_some() {
            Some(self.line(s.line).to_string())
        } else {
            None
        };

        if !on_enter_rules.is_empty() {
            let line_text = line.as_deref().unwrap_or("");
            let before_cursor: String = line_text.chars().take(s.col).collect();
            let after_cursor: String = line_text.chars().skip(s.col).collect();
            let need_previous = on_enter_rules
                .iter()
                .any(|rule| rule.previous_line_text.is_some());
            let previous_line = if need_previous && s.line > 0 {
                self.line(s.line - 1).to_string()
            } else {
                String::new()
            };
            if let Some(rule) = on_enter_rules.iter().find(|rule| {
                rule.before_text.is_match(&before_cursor)
                    && rule
                        .after_text
                        .as_ref()
                        .is_none_or(|re| re.is_match(&after_cursor))
                    && rule
                        .previous_line_text
                        .as_ref()
                        .is_none_or(|re| re.is_match(&previous_line))
            }) {
                let action = &rule.action;
                let append = action.append_text.as_deref().unwrap_or("");
                let (indent, trailing, cursor) = match action.indent_action {
                    IndentAction::None => {
                        let indent = trim_indent_chars(leading, action.remove_text);
                        let col = indent.chars().count() + append.chars().count();
                        (indent, String::new(), Position::new(s.line + 1, col))
                    }
                    IndentAction::Indent => {
                        let indent =
                            trim_indent_chars(format!("{leading}{INDENT}"), action.remove_text);
                        let col = indent.chars().count() + append.chars().count();
                        (indent, String::new(), Position::new(s.line + 1, col))
                    }
                    IndentAction::IndentOutdent => {
                        let indent =
                            trim_indent_chars(format!("{leading}{INDENT}"), action.remove_text);
                        let col = indent.chars().count() + append.chars().count();
                        (
                            indent,
                            format!("\n{leading}"),
                            Position::new(s.line + 1, col),
                        )
                    }
                    IndentAction::Outdent => {
                        let indent =
                            trim_indent_chars(outdent_indent(&leading), action.remove_text);
                        let col = indent.chars().count() + append.chars().count();
                        (indent, String::new(), Position::new(s.line + 1, col))
                    }
                };
                let text = format!("\n{indent}{append}{trailing}");
                return (text, cursor);
            }
        }

        let bracket_pairs: &[(String, String)] =
            match config.as_ref().and_then(|c| c.brackets.as_deref()) {
                Some(pairs) => pairs,
                None => builtin_bracket_pairs(),
            };
        let next_char = if s.col < line_len {
            self.rope.char_at(line_start + s.col)
        } else {
            None
        };
        let mut trimmed_end = s.col.min(line_len);
        while trimmed_end > 0 {
            match self.rope.char_at(line_start + trimmed_end - 1) {
                Some(ch) if ch.is_whitespace() => trimmed_end -= 1,
                _ => break,
            }
        }
        let prefix_ends_with = |pattern: &str| -> bool {
            let count = pattern.chars().count();
            if count == 0 || count > trimmed_end {
                return false;
            }
            let start = trimmed_end - count;
            pattern.chars().enumerate().all(|(k, expected)| {
                self.rope.char_at(line_start + start + k) == Some(expected)
            })
        };
        let suffix_after_ws_starts_with = |pattern: &str| -> bool {
            if pattern.is_empty() {
                return true;
            }
            let mut col = s.col.min(line_len);
            while col < line_len {
                if self
                    .rope
                    .char_at(line_start + col)
                    .is_some_and(|ch| ch.is_whitespace())
                {
                    col += 1;
                } else {
                    break;
                }
            }
            pattern.chars().enumerate().all(|(k, expected)| {
                let idx = col + k;
                idx < line_len && self.rope.char_at(line_start + idx) == Some(expected)
            })
        };
        let closes = bracket_pairs.iter().any(|(_, close)| {
            if close.is_empty() {
                false
            } else if close.chars().count() == 1 {
                next_char == close.chars().next()
            } else {
                suffix_after_ws_starts_with(close)
            }
        });
        let matched_bracket = bracket_pairs.iter().any(|(open, close)| {
            if open.is_empty() || close.is_empty() || !prefix_ends_with(open) {
                return false;
            }
            if close.chars().count() == 1 {
                next_char == close.chars().next()
            } else {
                suffix_after_ws_starts_with(close)
            }
        });
        let fallback_opens = bracket_pairs
            .iter()
            .any(|(open, _)| !open.is_empty() && prefix_ends_with(open))
            || (self.language == Language::Python && prefix_ends_with(":"));

        let (base_indent, extra) = if let Some(rules) = indentation_rules {
            let line_text = line.as_deref().unwrap_or("");
            let unindented = rules
                .unindented_line
                .as_ref()
                .is_some_and(|re| re.is_match(line_text));
            if unindented {
                (leading, false)
            } else {
                let decrease = rules
                    .decrease_indent
                    .as_ref()
                    .is_some_and(|re| re.is_match(line_text));
                let increase = rules
                    .increase_indent
                    .as_ref()
                    .is_some_and(|re| re.is_match(line_text));
                let indent_next = rules
                    .indent_next_line
                    .as_ref()
                    .is_some_and(|re| re.is_match(line_text));
                let base = if decrease {
                    outdent_indent(&leading)
                } else {
                    leading
                };
                let extra = increase || indent_next || matched_bracket;
                (base, extra)
            }
        } else {
            let opens = matched_bracket || fallback_opens;
            (leading, opens)
        };

        let first_indent = if extra {
            format!("{base_indent}{INDENT}")
        } else {
            base_indent.clone()
        };
        if extra && closes {
            let text = format!("\n{first_indent}\n{base_indent}");
            let cursor = Position::new(s.line + 1, first_indent.chars().count());
            (text, cursor)
        } else {
            let text = format!("\n{first_indent}");
            let cursor = Position::new(s.line + 1, first_indent.chars().count());
            (text, cursor)
        }
    }

    pub fn delete_backward(&mut self) {
        if let Some((s, e)) = self.selected_range() {
            self.commit(s, e, "", Selection::new(s), Coalesce::None);
            return;
        }
        let c = self.cursor();
        if c.col > 0 {
            let start = Position::new(c.line, c.col - 1);
            // Backspace between an empty configured pair deletes both characters.
            let is_pair = {
                let config = self.language.language_configuration();
                let pairs: &[AutoClosingPair] =
                    match config.as_ref().and_then(|c| c.auto_closing_pairs.as_deref()) {
                        Some(pairs) => pairs,
                        None => builtin_auto_closing_pairs(),
                    };
                let line_len = self.line_len(c.line);
                let line_start = self.rope.line_start(c.line);
                let prev = self.rope.char_at(line_start + c.col - 1);
                let next = if c.col < line_len {
                    self.rope.char_at(line_start + c.col)
                } else {
                    None
                };
                match (prev, next) {
                    (Some(prev), Some(next)) => pairs.iter().any(|pair| {
                        single_char(&pair.open) == Some(prev)
                            && single_char(&pair.close) == Some(next)
                    }),
                    _ => false,
                }
            };
            if is_pair {
                let end = Position::new(c.line, c.col + 1);
                self.commit(start, end, "", Selection::new(start), Coalesce::None);
            } else {
                self.commit(start, c, "", Selection::new(start), Coalesce::Backspace);
            }
        } else if c.line > 0 {
            let prev_len = self.line_len(c.line - 1);
            let start = Position::new(c.line - 1, prev_len);
            self.commit(start, c, "", Selection::new(start), Coalesce::None);
        }
    }

    pub fn delete_forward(&mut self) {
        if let Some((s, e)) = self.selected_range() {
            self.commit(s, e, "", Selection::new(s), Coalesce::None);
            return;
        }
        let c = self.cursor();
        if c.col < self.line_len(c.line) {
            let end = Position::new(c.line, c.col + 1);
            self.commit(c, end, "", Selection::new(c), Coalesce::Delete);
        } else if c.line + 1 < self.rope.line_count() {
            let end = Position::new(c.line + 1, 0);
            self.commit(c, end, "", Selection::new(c), Coalesce::None);
        }
    }

    pub fn delete_word_backward(&mut self) {
        if let Some((s, e)) = self.selected_range() {
            self.commit(s, e, "", Selection::new(s), Coalesce::None);
            return;
        }
        let c = self.cursor();
        if c.col == 0 {
            if c.line > 0 {
                let prev_len = self.line_len(c.line - 1);
                let start = Position::new(c.line - 1, prev_len);
                self.commit(start, c, "", Selection::new(start), Coalesce::None);
            }
            return;
        }
        let pattern = self
            .language
            .language_configuration()
            .and_then(|c| c.word_pattern.clone());
        let is_word = |c: char| is_word_char_with(c, pattern.as_ref());
        let len = self.line_len(c.line);
        let line_start = self.rope.line_start(c.line);
        let mut i = c.col.min(len);
        while i > 0 && !is_word(self.rope.char_at(line_start + i - 1).unwrap_or('\0')) {
            i -= 1;
        }
        while i > 0 && is_word(self.rope.char_at(line_start + i - 1).unwrap_or('\0')) {
            i -= 1;
        }
        if i == c.col {
            i = c.col - 1;
        }
        let start = Position::new(c.line, i);
        self.commit(start, c, "", Selection::new(start), Coalesce::None);
    }

    /// End position deleted by `delete_word_forward` from `pos`.
    pub(crate) fn delete_word_forward_target(&self, pos: Position) -> Position {
        let pos = self.clamp_pos(pos);
        let len = self.line_len(pos.line);
        if pos.col >= len {
            if pos.line + 1 < self.rope.line_count() {
                return Position::new(pos.line + 1, 0);
            }
            return pos;
        }
        let pattern = self
            .language
            .language_configuration()
            .and_then(|c| c.word_pattern.clone());
        let is_word = |c: char| is_word_char_with(c, pattern.as_ref());
        let line_start = self.rope.line_start(pos.line);
        let mut i = pos.col;
        while i < len && !is_word(self.rope.char_at(line_start + i).unwrap_or('\0')) {
            i += 1;
        }
        while i < len && is_word(self.rope.char_at(line_start + i).unwrap_or('\0')) {
            i += 1;
        }
        if i == pos.col {
            i = (pos.col + 1).min(len);
        }
        Position::new(pos.line, i)
    }

    /// Delete from the cursor through the end of the next word (Ctrl+Delete),
    /// or the newline at the end of a line, matching VS Code's Delete Word
    /// Right action.
    pub fn delete_word_forward(&mut self) {
        if let Some((s, e)) = self.selected_range() {
            self.commit(s, e, "", Selection::new(s), Coalesce::None);
            return;
        }
        let c = self.cursor();
        let end = self.delete_word_forward_target(c);
        if end != c {
            self.commit(c, end, "", Selection::new(c), Coalesce::None);
        }
    }

    pub fn delete_to_line_start(&mut self) {
        if let Some((s, e)) = self.selected_range() {
            self.commit(s, e, "", Selection::new(s), Coalesce::None);
            return;
        }
        let c = self.cursor();
        let start = Position::new(c.line, 0);
        if start != c {
            self.commit(start, c, "", Selection::new(start), Coalesce::None);
        }
    }

    pub fn delete_to_line_end(&mut self) {
        if let Some((s, e)) = self.selected_range() {
            self.commit(s, e, "", Selection::new(s), Coalesce::None);
            return;
        }
        let c = self.cursor();
        let end = Position::new(c.line, self.line_len(c.line));
        if end != c {
            self.commit(c, end, "", Selection::new(c), Coalesce::None);
        }
    }

    fn plan_copy_line_down(&self, state: Selection) -> SelectionEditPlan {
        let original =
            Selection::between(self.clamp_pos(state.anchor), self.clamp_pos(state.cursor));
        let (start, end) = original.normalized();
        let reversed = original.anchor > original.cursor;
        let mut s_end = end;
        if start.line < s_end.line && s_end.col == 0 {
            s_end = Position::new(s_end.line - 1, self.line_len(s_end.line - 1));
        }
        let mut source_text = String::new();
        for line in start.line..=s_end.line {
            if line > start.line {
                source_text.push('\n');
            }
            source_text.push_str(&self.line(line));
        }
        let block_lines = s_end.line - start.line + 1;
        let insert_text = format!("{source_text}\n");
        let insert_pos = Position::new(start.line, 0);
        let new_start = Position::new(start.line + block_lines, start.col);
        let new_end = Position::new(end.line + block_lines, end.col);
        let selection_after = if reversed {
            Selection::between(new_end, new_start)
        } else {
            Selection::between(new_start, new_end)
        };
        SelectionEditPlan {
            edits: vec![(insert_pos, insert_pos, insert_text)],
            selection_after,
        }
    }

    fn plan_duplicate_selection(&self, state: Selection) -> SelectionEditPlan {
        let original =
            Selection::between(self.clamp_pos(state.anchor), self.clamp_pos(state.cursor));
        if original.is_empty() {
            return self.plan_copy_line_down(original);
        }
        let (start, end) = original.normalized();
        let text = self.slice(start, end);
        let after = Self::end_of_text(end, &text);
        SelectionEditPlan {
            edits: vec![(end, end, text)],
            selection_after: Selection::between(end, after),
        }
    }

    /// Duplicate the current selection inline, or duplicate the current line
    /// when there is no selection, matching VS Code's Duplicate Selection
    /// command. The duplicate is left selected. Returns true when the buffer
    /// changed.
    pub fn duplicate_selection(&mut self) -> bool {
        let plan = self.plan_duplicate_selection(self.selection);
        self.apply_plan_single(Some(plan))
    }

    /// Duplicate each selection inline (or each empty cursor's line) as one
    /// atomic edit.
    pub(crate) fn duplicate_selection_multi(&mut self, states: &mut [Selection]) -> bool {
        let original = states.to_vec();
        let plans: Vec<Option<SelectionEditPlan>> = original
            .iter()
            .map(|state| Some(self.plan_duplicate_selection(*state)))
            .collect();
        self.apply_selection_plans_multi(states, plans)
    }

    fn plan_transpose(&self, state: Selection) -> Option<SelectionEditPlan> {
        if !state.is_empty() {
            return None;
        }
        let cursor = self.clamp_pos(state.cursor);
        let line_count = self.line_count();
        let line_len = self.line_len(cursor.line);
        if cursor.col >= line_len {
            if cursor.line + 1 >= line_count {
                return None;
            }
            let start = Position::new(cursor.line, cursor.col.saturating_sub(1));
            let end = Position::new(cursor.line + 1, 0);
            let value = self.slice(start, end);
            let reversed: String = value.chars().rev().collect();
            let after = Self::end_of_text(start, &reversed);
            return Some(SelectionEditPlan {
                edits: vec![(start, end, reversed)],
                selection_after: Selection::new(after),
            });
        }
        let start = Position::new(cursor.line, cursor.col.saturating_sub(1));
        let end = Position::new(cursor.line, cursor.col + 1);
        let value = self.slice(start, end);
        let reversed: String = value.chars().rev().collect();
        let after = Position::new(cursor.line, cursor.col + 1);
        Some(SelectionEditPlan {
            edits: vec![(start, end, reversed)],
            selection_after: Selection::new(after),
        })
    }

    /// Transpose the characters around the cursor, matching VS Code's
    /// Transpose Characters around the Cursor command. At the end of a line
    /// the previous character swaps with the following line break. Non-empty
    /// selections are ignored.
    pub fn transpose(&mut self) -> bool {
        let plan = self.plan_transpose(self.selection);
        self.apply_plan_single(plan)
    }

    /// Transpose the characters around every collapsed cursor as one atomic
    /// edit.
    pub(crate) fn transpose_multi(&mut self, states: &mut [Selection]) -> bool {
        let original = states.to_vec();
        let plans: Vec<Option<SelectionEditPlan>> = original
            .iter()
            .map(|state| self.plan_transpose(*state))
            .collect();
        self.apply_selection_plans_multi(states, plans)
    }

    fn plan_delete_all_left(&self, state: Selection) -> Option<SelectionEditPlan> {
        let original =
            Selection::between(self.clamp_pos(state.anchor), self.clamp_pos(state.cursor));
        let (start, end) = original.normalized();
        let (edit_start, edit_end) = if !original.is_empty() {
            (Position::new(start.line, 0), end)
        } else if start.col == 0 {
            if start.line == 0 {
                return None;
            }
            let prev = Position::new(start.line - 1, self.line_len(start.line - 1));
            (prev, start)
        } else {
            (Position::new(start.line, 0), start)
        };
        if edit_start == edit_end {
            return None;
        }
        Some(SelectionEditPlan {
            edits: vec![(edit_start, edit_end, String::new())],
            selection_after: Selection::new(edit_start),
        })
    }

    /// Delete from the start of the selected line(s) through the cursor (or
    /// selection end), or join with the previous line at column zero, matching
    /// VS Code's Delete All Left command. Returns true when the buffer changed.
    pub fn delete_all_left(&mut self) -> bool {
        let plan = self.plan_delete_all_left(self.selection);
        self.apply_plan_single(plan)
    }

    /// Delete all left for every selection as one atomic edit.
    pub(crate) fn delete_all_left_multi(&mut self, states: &mut [Selection]) -> bool {
        let original = states.to_vec();
        let plans: Vec<Option<SelectionEditPlan>> = original
            .iter()
            .map(|state| self.plan_delete_all_left(*state))
            .collect();
        self.apply_selection_plans_multi(states, plans)
    }

    fn plan_delete_all_right(&self, state: Selection) -> Option<SelectionEditPlan> {
        let original =
            Selection::between(self.clamp_pos(state.anchor), self.clamp_pos(state.cursor));
        let (start, end) = original.normalized();
        let (edit_start, edit_end) = if !original.is_empty() {
            (start, end)
        } else {
            let line_len = self.line_len(start.line);
            if start.col < line_len {
                (start, Position::new(start.line, line_len))
            } else {
                if start.line + 1 >= self.line_count() {
                    return None;
                }
                (start, Position::new(start.line + 1, 0))
            }
        };
        if edit_start == edit_end {
            return None;
        }
        Some(SelectionEditPlan {
            edits: vec![(edit_start, edit_end, String::new())],
            selection_after: Selection::new(edit_start),
        })
    }

    /// Delete from the cursor (or selection start) to the end of the line, or
    /// join with the next line at line end, matching VS Code's Delete All Right
    /// command. Non-empty selections are deleted exactly. Returns true when the
    /// buffer changed.
    pub fn delete_all_right(&mut self) -> bool {
        let plan = self.plan_delete_all_right(self.selection);
        self.apply_plan_single(plan)
    }

    /// Delete all right for every selection as one atomic edit.
    pub(crate) fn delete_all_right_multi(&mut self, states: &mut [Selection]) -> bool {
        let original = states.to_vec();
        let plans: Vec<Option<SelectionEditPlan>> = original
            .iter()
            .map(|state| self.plan_delete_all_right(*state))
            .collect();
        self.apply_selection_plans_multi(states, plans)
    }

    /// Tab: indent the selected lines, or insert spaces at the cursor.
    pub fn indent(&mut self) {
        if let Some((s, e)) = self.selected_range() {
            if e.line > s.line {
                let first = s.line;
                let mut last = e.line;
                if e.col == 0 {
                    last -= 1;
                }
                let start = Position::new(first, 0);
                let end = Position::new(last, self.line_len(last));
                let old = self.slice(start, end);
                let new: String = old
                    .split('\n')
                    .map(|l| format!("{INDENT}{l}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let shift = |p: Position| -> Position {
                    if p.line >= first && p.line <= last {
                        Position::new(p.line, p.col + INDENT.len())
                    } else {
                        p
                    }
                };
                let anchor = shift(self.selection.anchor);
                let cursor = shift(self.selection.cursor);
                self.commit(
                    start,
                    end,
                    &new,
                    Selection::between(anchor, cursor),
                    Coalesce::None,
                );
                return;
            }
        }
        self.insert_text(INDENT);
    }

    /// Shift+Tab: remove one indent level from the selected lines (or current).
    pub fn outdent(&mut self) {
        let (first, last, has_selection) = match self.selected_range() {
            Some((s, e)) => {
                let mut last = e.line;
                if e.col == 0 && e.line > s.line {
                    last -= 1;
                }
                (s.line, last, true)
            }
            None => {
                let l = self.cursor().line;
                (l, l, false)
            }
        };
        let start = Position::new(first, 0);
        let end = Position::new(last, self.line_len(last));
        let old = self.slice(start, end);
        let mut removed_per_line = Vec::new();
        let new: Vec<String> = old
            .split('\n')
            .map(|l| {
                if let Some(rest) = l.strip_prefix('\t') {
                    removed_per_line.push(1);
                    rest.to_string()
                } else {
                    let spaces = l.chars().take_while(|c| *c == ' ').count().min(TAB_WIDTH);
                    removed_per_line.push(spaces);
                    l.chars().skip(spaces).collect()
                }
            })
            .collect();
        if removed_per_line.iter().all(|n| *n == 0) {
            return;
        }
        let new = new.join("\n");
        let (anchor, cursor) = if has_selection {
            let adjust = |p: Position| -> Position {
                if p.line >= first && p.line <= last {
                    let removed = removed_per_line[p.line - first];
                    Position::new(p.line, p.col.saturating_sub(removed))
                } else {
                    p
                }
            };
            (adjust(self.selection.anchor), adjust(self.selection.cursor))
        } else {
            let removed = removed_per_line[0];
            let c = self.cursor();
            let pos = Position::new(c.line, c.col.saturating_sub(removed));
            (pos, pos)
        };
        self.commit(
            start,
            end,
            &new,
            Selection::between(anchor, cursor),
            Coalesce::None,
        );
    }

    /// Delete the current selection (used by cut and paste).
    pub fn delete_selection(&mut self) -> String {
        let Some((s, e)) = self.selected_range() else {
            return String::new();
        };
        let text = self.slice(s, e);
        self.commit(s, e, "", Selection::new(s), Coalesce::None);
        text
    }

    /// Monotonic marker used to group the undo entries created by one
    /// multi-cursor edit into a single undo step.
    pub(crate) fn undo_revision_marker(&self) -> u64 {
        self.next_revision
    }

    /// Merge every undo entry created since `marker` into one step. Undo
    /// restores `selection_before`; redo restores the current selection.
    pub(crate) fn merge_undo_since(&mut self, marker: u64, selection_before: Selection) {
        let Some(start) = self.undo.iter().position(|entry| entry.after_rev >= marker) else {
            return;
        };
        let entries = self.undo.split_off(start);
        let mut iter = entries.into_iter();
        let Some(mut merged) = iter.next() else {
            return;
        };
        for entry in iter {
            merged.edits.extend(entry.edits);
            merged.after = entry.after;
            merged.after_rev = entry.after_rev;
        }
        merged.before = Selection::between(
            self.clamp_pos(selection_before.anchor),
            self.clamp_pos(selection_before.cursor),
        );
        merged.after = self.selection;
        merged.coalesce = Coalesce::None;
        self.undo.push(merged);
    }

    pub fn undo(&mut self) -> bool {
        let Some(mut entry) = self.undo.pop() else {
            return false;
        };
        self.snippet = None;
        let edits = std::mem::take(&mut entry.edits);
        for edit in edits.iter().rev() {
            let end_new = Self::end_of_text(edit.start, &edit.new_text);
            self.replace_span(edit.start, end_new, &edit.old_text);
        }
        entry.edits = edits;
        self.selection = Selection::between(
            self.clamp_pos(entry.before.anchor),
            self.clamp_pos(entry.before.cursor),
        );
        let before_rev = entry.before_rev;
        entry.coalesce = Coalesce::None;
        self.redo.push(entry);
        // The restored undo entry must not absorb subsequent typing that
        // happens to start at its insertion point.
        self.break_coalesce();
        self.revision = before_rev;
        self.goal_col = None;
        self.refresh_dirty();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(mut entry) = self.redo.pop() else {
            return false;
        };
        self.snippet = None;
        let edits = std::mem::take(&mut entry.edits);
        for edit in edits.iter() {
            let end_old = Self::end_of_text(edit.start, &edit.old_text);
            self.replace_span(edit.start, end_old, &edit.new_text);
        }
        entry.edits = edits;
        self.selection = Selection::between(
            self.clamp_pos(entry.after.anchor),
            self.clamp_pos(entry.after.cursor),
        );
        let after_rev = entry.after_rev;
        entry.coalesce = Coalesce::None;
        self.undo.push(entry);
        self.revision = after_rev;
        self.goal_col = None;
        self.refresh_dirty();
        true
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    // ---- saving -----------------------------------------------------------

    fn write_atomic(&self, path: &Path) -> std::io::Result<()> {
        const MAX_TEMP_ATTEMPTS: u32 = 32;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "bucode".to_string());
        let permissions = std::fs::metadata(path).ok().map(|meta| meta.permissions());
        let base = format!(
            ".{name}.bucode-tmp-{}-{}",
            std::process::id(),
            self.version
        );
        let mut created = None;
        let mut last_exists = None;
        for attempt in 0..MAX_TEMP_ATTEMPTS {
            let file_name = if attempt == 0 {
                base.clone()
            } else {
                format!("{base}-{attempt}")
            };
            let candidate = path.with_file_name(file_name);
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            match options.open(&candidate) {
                Ok(file) => {
                    created = Some((candidate, file));
                    break;
                }
                // `create_new` uses O_EXCL: never follow a pre-existing temp
                // symlink or truncate another process's temp file.
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_exists = Some(err);
                }
                Err(err) => return Err(err),
            }
        }
        let Some((tmp, file)) = created else {
            return Err(last_exists.unwrap_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "could not create temporary file",
                )
            }));
        };
        let result = (|| -> std::io::Result<()> {
            if let Some(permissions) = permissions {
                file.set_permissions(permissions)?;
            }
            let mut writer = std::io::BufWriter::new(file);
            self.rope.write_to(&mut writer)?;
            writer.flush()?;
            let handle = writer.into_inner().map_err(|e| e.into_error())?;
            handle.sync_all().ok();
            drop(handle);
            std::fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    pub fn save(&mut self) -> std::io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "no path",
            ));
        };
        self.write_atomic(&path)?;
        self.disk_mtime = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        self.saved_revision = self.revision;
        self.dirty = false;
        // Saving must end the current typing run so an undo after saving
        // returns to the saved state instead of skipping past it.
        self.break_coalesce();
        Ok(())
    }

    pub fn save_as(&mut self, path: PathBuf) -> std::io::Result<()> {
        let old_path = self.path.clone();
        let old_lang = self.language;
        self.path = Some(path.clone());
        self.language = Language::from_path(&path);
        match self.write_atomic(&path) {
            Ok(()) => {
                self.syntax.set_language(self.language, self.rope.line_count());
                self.disk_mtime = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
                self.saved_revision = self.revision;
                self.dirty = false;
                self.break_coalesce();
                Ok(())
            }
            Err(e) => {
                self.path = old_path;
                self.language = old_lang;
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> TextDocument {
        TextDocument::from_text(None, text)
    }

    fn vscode_pos(line: usize, col: usize) -> Position {
        Position::new(line - 1, col - 1)
    }

    fn vscode_selection(
        start_line: usize,
        start_col: usize,
        end_line: usize,
        end_col: usize,
    ) -> Selection {
        Selection::between(
            vscode_pos(start_line, start_col),
            vscode_pos(end_line, end_col),
        )
    }

    fn assert_shift_doc(
        mut d: TextDocument,
        selection: Selection,
        is_unshift: bool,
        tab_size: usize,
        indent_size: usize,
        insert_spaces: bool,
        use_tab_stops: bool,
        expected_lines: &[&str],
        expected_selection: Selection,
    ) {
        let before = d.text();
        d.selection = selection;
        let changed = d.shift_lines(
            is_unshift,
            tab_size,
            indent_size,
            insert_spaces,
            use_tab_stops,
        );
        let expected_text = expected_lines.join("\n");
        assert_eq!(d.text(), expected_text);
        assert_eq!(d.selection, expected_selection);
        assert_eq!(changed, before != expected_text);
    }

    fn assert_shift_cmd(
        lines: &[&str],
        selection: Selection,
        is_unshift: bool,
        use_tab_stops: bool,
        expected_lines: &[&str],
        expected_selection: Selection,
    ) {
        assert_shift_doc(
            doc(&lines.join("\n")),
            selection,
            is_unshift,
            4,
            4,
            false,
            use_tab_stops,
            expected_lines,
            expected_selection,
        );
    }

    fn doc_block_comment_doc(language_id: &str, lines: &[&str]) -> TextDocument {
        configured_doc(
            language_id,
            serde_json::json!({
                "brackets": [["(", ")"], ["{", "}"], ["[", "]"]],
                "onEnterRules": [
                    {
                        "beforeText": "^\\s*/\\*\\*([^/*].*)?$",
                        "action": { "indentAction": 0, "appendText": " * " }
                    },
                    {
                        "beforeText": "^(\\t| )* \\*( .*)?$",
                        "action": { "indentAction": 0, "appendText": "* " }
                    },
                    {
                        "beforeText": "^(\\t| )* \\*/\\s*$",
                        "action": { "indentAction": 0, "removeText": 1 }
                    }
                ]
            }),
            &lines.join("\n"),
        )
    }

    #[test]
    fn insert_typing_and_undo_redo() {
        let mut d = doc("");
        d.insert_text("hello");
        assert_eq!(d.text(), "hello");
        assert_eq!(d.cursor(), Position::new(0, 5));
        assert!(d.dirty);
        // typing consecutive chars coalesces into one undo step
        assert!(d.undo());
        assert_eq!(d.text(), "");
        assert_eq!(d.cursor(), Position::new(0, 0));
        assert!(d.redo());
        assert_eq!(d.text(), "hello");
    }

    #[test]
    fn typing_groups_break_on_cursor_move() {
        let mut d = doc("");
        d.insert_text("ab");
        d.move_cursor(Motion::Left, false);
        d.insert_text("X");
        assert_eq!(d.text(), "aXb");
        d.undo();
        assert_eq!(d.text(), "ab");
        d.undo();
        assert_eq!(d.text(), "");
    }

    #[test]
    fn typing_after_undo_does_not_merge_with_restored_entry() {
        let mut d = doc("");
        d.type_char('a');
        d.insert_text("bc");
        assert_eq!(d.text(), "abc");
        assert!(d.undo());
        assert_eq!(d.text(), "a");
        d.type_char('X');
        assert_eq!(d.text(), "aX");
        assert!(d.undo());
        assert_eq!(d.text(), "a");
        assert!(d.undo());
        assert_eq!(d.text(), "");
    }

    #[test]
    fn insert_newline_splits_lines() {
        let mut d = doc("let x = 1;");
        d.set_cursor(Position::new(0, 3), false);
        d.insert_newline();
        assert_eq!(d.text(), "let\n x = 1;");
        assert_eq!(d.cursor(), Position::new(1, 0));
    }

    #[test]
    fn insert_snippet_placeholders_tab_stops_and_cancel() {
        let mut d = doc("");
        assert!(d.insert_snippet("${1:name}(${2:arg})", None));
        assert_eq!(d.text(), "name(arg)");
        assert!(d.snippet_active());
        assert_eq!(d.selected_text(), "name");
        // Typing replaces the selected placeholder, then inserts inside the
        // now-point stop without reopening the placeholder.
        d.type_char('f');
        d.type_char('n');
        assert_eq!(d.text(), "fn(arg)");
        assert!(d.snippet_tab(true));
        assert_eq!(d.selected_text(), "arg");
        d.type_char('x');
        assert_eq!(d.text(), "fn(x)");
        assert!(d.snippet_tab(true));
        assert_eq!(d.cursor(), Position::new(0, 5));
        assert!(!d.snippet_active());
        assert!(!d.snippet_tab(true));

        // Escape/cancel leaves inserted text intact but ends snippet mode.
        assert!(d.insert_snippet("[$1-$2]", None));
        assert_eq!(d.text(), "fn(x)[-]");
        assert!(d.snippet_active());
        assert!(d.cancel_snippet());
        assert!(!d.snippet_active());
        assert!(!d.snippet_tab(true));
        assert_eq!(d.text(), "fn(x)[-]");

        // Shift+Tab navigates back to the previous active tab stop.
        let mut back = doc("");
        assert!(back.insert_snippet("$1-$2", None));
        back.type_char('a');
        assert!(back.snippet_tab(true));
        back.type_char('b');
        assert!(back.snippet_tab(false));
        assert!(back.snippet_active());
        assert_eq!(back.cursor(), Position::new(0, 1));
        assert_eq!(back.text(), "a-b");
    }

    #[test]
    fn insert_snippet_mirrors_repeated_stops_and_updates_transforms() {
        let mut d = doc("");
        assert!(d.insert_snippet("${1:name} = $1;", None));
        assert_eq!(d.text(), "name = name;");
        d.type_char('f');
        assert_eq!(d.text(), "f = f;");
        d.type_char('n');
        assert_eq!(d.text(), "fn = fn;");
        assert_eq!(d.selected_text(), "");
        assert!(d.snippet_tab(true));
        assert!(!d.snippet_active());
        assert_eq!(d.text(), "fn = fn;");

        let mut t = doc("");
        assert!(t.insert_snippet("${1:foo} ${1/(.*)/${1:/upcase}/}", None));
        assert_eq!(t.text(), "foo FOO");
        t.type_char('b');
        assert_eq!(t.text(), "b B");
        t.type_char('a');
        assert_eq!(t.text(), "ba BA");
        assert!(t.snippet_tab(true));
        assert_eq!(t.text(), "ba BA");
        assert!(!t.snippet_active());

        let mut n = doc("");
        assert!(n.insert_snippet("${1:${2:name}}(${3:arg})", None));
        assert_eq!(n.text(), "name(arg)");
        assert_eq!(n.selected_text(), "name");
        assert!(n.snippet_tab(true));
        assert_eq!(n.selected_text(), "name");
        assert!(n.snippet_tab(true));
        assert_eq!(n.selected_text(), "arg");
        n.type_char('x');
        assert_eq!(n.text(), "name(x)");
    }

    #[test]
    fn auto_indent_after_brace() {
        let mut d = TextDocument::from_text(Some(PathBuf::from("a.rs")), "fn main() {");
        d.set_cursor(Position::new(0, 11), false);
        d.insert_newline();
        assert_eq!(d.text(), "fn main() {\n    ");
        assert_eq!(d.cursor(), Position::new(1, 4));
    }

    #[test]
    fn newline_between_braces_indents_and_closes() {
        let mut d = TextDocument::from_text(Some(PathBuf::from("a.rs")), "fn main() {}");
        d.set_cursor(Position::new(0, 11), false);
        d.insert_newline();
        assert_eq!(d.text(), "fn main() {\n    \n}");
        assert_eq!(d.cursor(), Position::new(1, 4));
    }

    #[test]
    fn delete_backward_coalesces_and_joins_lines() {
        let mut d = doc("abc\ndef");
        d.set_cursor(Position::new(1, 0), false);
        d.delete_backward();
        assert_eq!(d.text(), "abcdef");
        assert_eq!(d.cursor(), Position::new(0, 3));
        d.undo();
        assert_eq!(d.text(), "abc\ndef");
        let mut d = doc("abcd");
        d.set_cursor(Position::new(0, 4), false);
        d.delete_backward();
        d.delete_backward();
        assert_eq!(d.text(), "ab");
        d.undo();
        assert_eq!(d.text(), "abcd");
    }

    #[test]
    fn delete_selection_and_replace() {
        let mut d = doc("hello world");
        d.set_selection(Position::new(0, 0), Position::new(0, 5));
        assert_eq!(d.selected_text(), "hello");
        d.insert_text("bye");
        assert_eq!(d.text(), "bye world");
        assert_eq!(d.cursor(), Position::new(0, 3));
        assert_eq!(d.selected_range(), None);
    }

    #[test]
    fn delete_word_forward_handles_words_newlines_and_selections() {
        let mut d = doc("foo_bar baz\nqux\n");
        d.set_cursor(Position::new(0, 0), false);
        d.delete_word_forward();
        assert_eq!(d.text(), " baz\nqux\n");
        assert_eq!(d.cursor(), Position::new(0, 0));
        d.delete_word_forward();
        assert_eq!(d.text(), "\nqux\n");
        d.delete_word_forward();
        assert_eq!(d.text(), "qux\n");
        assert_eq!(d.cursor(), Position::new(0, 0));
        d.set_selection(Position::new(0, 0), Position::new(0, 3));
        d.delete_word_forward();
        assert_eq!(d.text(), "\n");
    }

    #[test]
    fn vertical_movement_clamps_and_remembers_goal() {
        let mut d = doc("12345\n1\n12345");
        d.set_cursor(Position::new(0, 4), false);
        d.move_cursor(Motion::Down, false);
        assert_eq!(d.cursor(), Position::new(1, 1));
        d.move_cursor(Motion::Down, false);
        assert_eq!(d.cursor(), Position::new(2, 4));
        d.move_cursor(Motion::Up, false);
        assert_eq!(d.cursor(), Position::new(1, 1));
    }

    #[test]
    fn word_movement_and_selection() {
        let mut d = doc("let foo_bar = baz();");
        d.set_cursor(Position::new(0, 0), false);
        d.move_cursor(Motion::WordRight, false);
        assert_eq!(d.cursor(), Position::new(0, 3));
        d.move_cursor(Motion::WordRight, false);
        assert_eq!(d.cursor(), Position::new(0, 11));
        d.move_cursor(Motion::WordLeft, true);
        assert_eq!(d.selected_text(), "foo_bar");
    }

    #[test]
    fn home_toggles_between_first_non_ws_and_zero() {
        let mut d = doc("    indented");
        d.set_cursor(Position::new(0, 10), false);
        d.move_cursor(Motion::Home, false);
        assert_eq!(d.cursor(), Position::new(0, 4));
        d.move_cursor(Motion::Home, false);
        assert_eq!(d.cursor(), Position::new(0, 0));
    }

    #[test]
    fn select_word_at_and_line_at() {
        let mut d = doc("foo bar_baz qux");
        d.select_word_at(Position::new(0, 6));
        assert_eq!(d.selected_text(), "bar_baz");
        d.select_line_at(0);
        assert_eq!(d.selected_text(), "foo bar_baz qux");
    }

    #[test]
    fn expand_line_selection_grows_to_last_line_end() {
        let mut d = doc("alpha\nbeta\ngamma");
        d.set_cursor(Position::new(0, 2), false);
        d.expand_line_selection();
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(1, 0))
        );
        d.expand_line_selection();
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(2, 0))
        );
        d.expand_line_selection();
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(2, 5))
        );
        // Further expansions keep the whole document selected.
        d.expand_line_selection();
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(2, 5))
        );

        // Reversed selections anchor at the start of the first selected line.
        d.set_selection(Position::new(2, 2), Position::new(1, 1));
        d.expand_line_selection();
        assert_eq!(
            d.selection,
            Selection::between(Position::new(1, 0), Position::new(2, 5))
        );
    }

    #[test]
    fn indent_and_outdent_lines() {
        let mut d = doc("a\nb\nc");
        d.set_selection(Position::new(0, 0), Position::new(1, 1));
        d.indent();
        assert_eq!(d.text(), "    a\n    b\nc");
        d.outdent();
        assert_eq!(d.text(), "a\nb\nc");
    }

    #[test]
    fn find_all_case_insensitive() {
        let d = doc("Foo foo\nfoo");
        let m = d.find_all("foo", false, 100);
        assert_eq!(m.len(), 3);
        assert_eq!(m[0].start, Position::new(0, 0));
        assert_eq!(m[0].end, Position::new(0, 3));
        let m2 = d.find_all("Foo", true, 100);
        assert_eq!(m2.len(), 1);
    }

    #[test]
    fn find_all_with_options_supports_whole_word_and_regex() {
        let d = doc("foo foobar foo_bar foo\nFoo foo");
        let spans = |matches: Vec<FindMatch>| -> Vec<(Position, Position)> {
            matches.into_iter().map(|m| (m.start, m.end)).collect()
        };

        let whole = d.find_all_with_options(
            "foo",
            FindOptions {
                case_sensitive: true,
                whole_word: true,
                regex: false,
                ..Default::default()
            },
            100,
        );
        assert_eq!(
            spans(whole),
            vec![
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 19), Position::new(0, 22)),
                (Position::new(1, 4), Position::new(1, 7)),
            ]
        );
        let whole_ci = d.find_all_with_options(
            "FOO",
            FindOptions {
                whole_word: true,
                ..Default::default()
            },
            100,
        );
        assert_eq!(
            spans(whole_ci),
            vec![
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 19), Position::new(0, 22)),
                (Position::new(1, 0), Position::new(1, 3)),
                (Position::new(1, 4), Position::new(1, 7)),
            ]
        );

        let regex_doc = doc("alpha1 alpha22\nBETA beta");
        let alpha = regex_doc.find_all_with_options(
            r"alpha\d+",
            FindOptions {
                regex: true,
                ..Default::default()
            },
            100,
        );
        assert_eq!(
            spans(alpha),
            vec![
                (Position::new(0, 0), Position::new(0, 6)),
                (Position::new(0, 7), Position::new(0, 14)),
            ]
        );
        let beta = regex_doc.find_all_with_options(
            "beta",
            FindOptions {
                regex: true,
                ..Default::default()
            },
            100,
        );
        assert_eq!(
            spans(beta),
            vec![
                (Position::new(1, 0), Position::new(1, 4)),
                (Position::new(1, 5), Position::new(1, 9)),
            ]
        );
        let regex_whole = d.find_all_with_options(
            "foo",
            FindOptions {
                regex: true,
                whole_word: true,
                ..Default::default()
            },
            100,
        );
        assert_eq!(
            spans(regex_whole),
            vec![
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 19), Position::new(0, 22)),
                (Position::new(1, 0), Position::new(1, 3)),
                (Position::new(1, 4), Position::new(1, 7)),
            ]
        );
        assert!(
            d.find_all_with_options(
                "(",
                FindOptions {
                    regex: true,
                    ..Default::default()
                },
                10
            )
            .is_empty()
        );

        // Whole-word filtering also applies to the non-ASCII case-insensitive
        // folding path.
        let unicode = doc("Äpfel Xäpfel äpfel");
        let hits = unicode.find_all_with_options(
            "äpfel",
            FindOptions {
                whole_word: true,
                ..Default::default()
            },
            10,
        );
        assert_eq!(
            spans(hits),
            vec![
                (Position::new(0, 0), Position::new(0, 5)),
                (Position::new(0, 13), Position::new(0, 18)),
            ]
        );
    }

    #[test]
    fn find_regex_spans_lines_and_preserves_unicode_positions() {
        let d = doc("start\nfoo\nbar\nend Ä\nfoo\nEND");
        let spans = |matches: Vec<FindMatch>| -> Vec<(Position, Position)> {
            matches.into_iter().map(|m| (m.start, m.end)).collect()
        };
        let multiline = d.find_all_with_options(
            r"start\nfoo\nbar",
            FindOptions {
                regex: true,
                ..Default::default()
            },
            10,
        );
        assert_eq!(
            spans(multiline),
            vec![(Position::new(0, 0), Position::new(2, 3))]
        );
        // ^ and $ remain line anchors in the whole-document regex path.
        let anchors = d.find_all_with_options(
            "^foo$",
            FindOptions {
                regex: true,
                case_sensitive: true,
                ..Default::default()
            },
            10,
        );
        assert_eq!(
            spans(anchors),
            vec![
                (Position::new(1, 0), Position::new(1, 3)),
                (Position::new(4, 0), Position::new(4, 3)),
            ]
        );
        // Non-ASCII characters before a match map to character columns.
        let unicode = d.find_all_with_options(
            r"Ä\nfoo",
            FindOptions {
                regex: true,
                case_sensitive: true,
                ..Default::default()
            },
            10,
        );
        assert_eq!(
            spans(unicode),
            vec![(Position::new(3, 4), Position::new(4, 3))]
        );
    }

    #[test]
    fn find_in_selection_restricts_literal_and_regex_matches() {
        let d = doc("foo x foo\nfoo foo\nfoo");
        let spans = |matches: Vec<FindMatch>| -> Vec<(Position, Position)> {
            matches.into_iter().map(|m| (m.start, m.end)).collect()
        };
        let selection = Some((Position::new(0, 6), Position::new(2, 1)));
        let literal = d.find_all_with_options(
            "foo",
            FindOptions {
                selection,
                ..Default::default()
            },
            10,
        );
        assert_eq!(
            spans(literal),
            vec![
                (Position::new(0, 6), Position::new(0, 9)),
                (Position::new(1, 0), Position::new(1, 3)),
                (Position::new(1, 4), Position::new(1, 7)),
            ]
        );
        let regex = d.find_all_with_options(
            r"foo\s+foo",
            FindOptions {
                regex: true,
                selection: Some((Position::new(0, 0), Position::new(1, 7))),
                ..Default::default()
            },
            10,
        );
        assert_eq!(
            spans(regex),
            vec![(Position::new(0, 6), Position::new(1, 3))]
        );
    }

    #[test]
    fn preserve_case_replace_projects_match_casing() {
        use super::preserve_case_replace;
        assert_eq!(preserve_case_replace("foo", "Bar"), "bar");
        assert_eq!(preserve_case_replace("FOO", "bar"), "BAR");
        assert_eq!(preserve_case_replace("Foo", "bar baz"), "Bar baz");
        assert_eq!(preserve_case_replace("fooBar", "baz"), "baz");
        assert_eq!(preserve_case_replace("123", "x"), "x");
        assert_eq!(preserve_case_replace("ÄÖ", "ä"), "Ä");
    }

    #[test]
    fn display_col_handles_tabs() {
        assert_eq!(display_col("\tfoo", 4), 7);
        assert_eq!(display_col("ab\tc", 3), 4);
        assert_eq!(expand_tabs("\tx", 0), "    x");
        assert_eq!(raw_col_for_display("\tfoo", 0), 0);
        assert_eq!(raw_col_for_display("\tfoo", 4), 1);
    }

    #[test]
    fn type_char_auto_closes_and_overtypes() {
        let mut d = TextDocument::from_text(Some(PathBuf::from("a.rs")), "call");
        d.set_cursor(Position::new(0, 4), false);
        d.type_char('(');
        assert_eq!(d.text(), "call()");
        assert_eq!(d.cursor(), Position::new(0, 5));
        d.type_char(')');
        assert_eq!(d.text(), "call()");
        assert_eq!(d.cursor(), Position::new(0, 6));
        d.undo();
        assert_eq!(d.text(), "call");
        // A quote after a word character does not pair.
        let mut d = doc("foo");
        d.set_cursor(Position::new(0, 3), false);
        d.type_char('"');
        assert_eq!(d.text(), "foo\"");
        // Inside whitespace it pairs.
        let mut d = doc("x ");
        d.set_cursor(Position::new(0, 2), false);
        d.type_char('"');
        assert_eq!(d.text(), "x \"\"");
        assert_eq!(d.cursor(), Position::new(0, 3));
    }

    #[test]
    fn backspace_between_pair_deletes_both() {
        let mut d = TextDocument::from_text(Some(PathBuf::from("a.rs")), "");
        d.type_char('{');
        assert_eq!(d.text(), "{}");
        d.delete_backward();
        assert_eq!(d.text(), "");
        assert_eq!(d.cursor(), Position::new(0, 0));
        d.undo();
        assert_eq!(d.text(), "{}");
    }

    #[test]
    fn toggle_line_comment_round_trip() {
        let mut d = TextDocument::from_text(Some(PathBuf::from("a.rs")), "let a = 1;\nlet b = 2;");
        d.set_selection(Position::new(0, 0), Position::new(1, 10));
        assert!(d.toggle_line_comment());
        assert_eq!(d.text(), "// let a = 1;\n// let b = 2;");
        assert_eq!(d.selection.anchor, Position::new(0, 3));
        assert!(d.toggle_line_comment());
        assert_eq!(d.text(), "let a = 1;\nlet b = 2;");
        // Python uses '#'
        let mut p = TextDocument::from_text(Some(PathBuf::from("a.py")), "x = 1");
        assert!(p.toggle_line_comment());
        assert_eq!(p.text(), "# x = 1");
        // Plain text has no line comment
        let mut t = doc("hello");
        assert!(!t.toggle_line_comment());
    }

    #[test]
    fn add_remove_and_multi_line_comments() {
        let mut d = TextDocument::from_text(
            Some(PathBuf::from("a.rs")),
            "// let a = 1;\nlet b = 2;",
        );
        assert!(d.remove_line_comment());
        assert_eq!(d.text(), "let a = 1;\nlet b = 2;");
        // Removing again is a no-op when no line is commented.
        assert!(!d.remove_line_comment());
        let mut added = TextDocument::from_text(Some(PathBuf::from("a.rs")), "// x");
        assert!(added.add_line_comment());
        assert_eq!(added.text(), "// // x");

        let mut multi = TextDocument::from_text(
            Some(PathBuf::from("a.rs")),
            "let a = 1;\nlet b = 2;\nlet c = 3;",
        );
        let mut states = [
            Selection::new(Position::new(0, 0)),
            Selection::new(Position::new(2, 0)),
        ];
        assert!(multi.line_comment_multi(&mut states, LineCommentMode::Toggle));
        assert_eq!(
            multi.text(),
            "// let a = 1;\nlet b = 2;\n// let c = 3;"
        );
        assert_eq!(states[0].anchor, Position::new(0, 3));
        assert_eq!(states[1].anchor, Position::new(2, 3));

        // Two selections on the same line comment it once.
        let mut shared = TextDocument::from_text(None, "alpha");
        shared.set_language(Language::JavaScript);
        let mut states = [
            Selection::new(Position::new(0, 1)),
            Selection::new(Position::new(0, 3)),
        ];
        assert!(shared.line_comment_multi(&mut states, LineCommentMode::Toggle));
        assert_eq!(shared.text(), "// alpha");
        assert_eq!(states[0].anchor, Position::new(0, 4));
        assert_eq!(states[1].anchor, Position::new(0, 6));
    }

    #[test]
    fn move_lines_up_and_down_preserve_text_and_selection() {
        let mut d = doc("one\ntwo\nthree");
        d.set_cursor(Position::new(0, 1), false);
        assert!(d.move_lines(true));
        assert_eq!(d.text(), "two\none\nthree");
        assert_eq!(d.cursor(), Position::new(1, 1));
        assert!(d.move_lines(true));
        assert_eq!(d.text(), "two\nthree\none");
        assert_eq!(d.cursor(), Position::new(2, 1));
        assert!(!d.move_lines(true));
        assert_eq!(d.text(), "two\nthree\none");
        assert_eq!(d.cursor(), Position::new(2, 1));
        assert!(d.move_lines(false));
        assert!(d.move_lines(false));
        assert_eq!(d.text(), "one\ntwo\nthree");
        assert_eq!(d.cursor(), Position::new(0, 1));
        assert!(!d.move_lines(false));

        // Reversed selection direction is preserved.
        d.set_selection(Position::new(0, 2), Position::new(0, 0));
        assert!(d.move_lines(true));
        assert_eq!(d.text(), "two\none\nthree");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(1, 2), Position::new(1, 0))
        );

        // Multi-line blocks move together and return to their place.
        let mut m = doc("one\ntwo\nthree\nfour");
        m.set_selection(Position::new(1, 1), Position::new(2, 2));
        assert!(m.move_lines(false));
        assert_eq!(m.text(), "two\nthree\none\nfour");
        assert_eq!(
            m.selection,
            Selection::between(Position::new(0, 1), Position::new(1, 2))
        );
        assert!(m.move_lines(true));
        assert_eq!(m.text(), "one\ntwo\nthree\nfour");
        assert_eq!(
            m.selection,
            Selection::between(Position::new(1, 1), Position::new(2, 2))
        );
    }

    #[test]
    fn move_lines_handles_trailing_selection_and_empty_lines() {
        // Selection ending at column 0 includes the previous line and follows
        // that line across moves.
        let mut d = doc("foo;\n\nfoo: {\n}");
        d.set_selection(Position::new(0, 0), Position::new(2, 0));
        assert!(d.move_lines(true));
        assert_eq!(d.text(), "foo: {\nfoo;\n\n}");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(1, 0), Position::new(3, 0))
        );
        assert!(d.move_lines(false));
        assert_eq!(d.text(), "foo;\n\nfoo: {\n}");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(2, 0))
        );

        // Empty line moves by swapping content with its neighbor and keeps
        // the cursor on the empty line.
        let mut e = doc("a\n\nb");
        e.set_cursor(Position::new(1, 0), false);
        assert!(e.move_lines(false));
        assert_eq!(e.text(), "\na\nb");
        assert_eq!(e.cursor(), Position::new(0, 0));
        assert!(e.move_lines(true));
        assert_eq!(e.text(), "a\n\nb");
        assert_eq!(e.cursor(), Position::new(1, 0));
        assert!(e.move_lines(true));
        assert_eq!(e.text(), "a\nb\n");
        assert_eq!(e.cursor(), Position::new(2, 0));

        let mut noop = doc("a\n\n");
        noop.set_cursor(Position::new(1, 0), false);
        assert!(!noop.move_lines(true));
        assert_eq!(noop.text(), "a\n\n");
        assert_eq!(noop.cursor(), Position::new(1, 0));

        let mut single = doc("only");
        assert!(!single.move_lines(true));
        assert!(!single.move_lines(false));
    }

    #[test]
    fn copy_lines_up_and_down_matches_vscode() {
        let mut d = doc("first\nsecond line\nthird line");
        d.set_cursor(Position::new(1, 2), false);
        assert!(d.copy_lines(true));
        assert_eq!(
            d.text(),
            "first\nsecond line\nsecond line\nthird line"
        );
        assert_eq!(d.cursor(), Position::new(2, 2));

        assert!(d.undo());
        d.set_cursor(Position::new(1, 2), false);
        assert!(d.copy_lines(false));
        assert_eq!(
            d.text(),
            "first\nsecond line\nsecond line\nthird line"
        );
        assert_eq!(d.cursor(), Position::new(1, 2));

        // Multi-line copy moves the cursor to the lower copy on copy down.
        let mut m = doc("a\nb\nc\nd");
        m.set_selection(Position::new(1, 0), Position::new(2, 1));
        assert!(m.copy_lines(true));
        assert_eq!(m.text(), "a\nb\nc\nb\nc\nd");
        assert_eq!(
            m.selection,
            Selection::between(Position::new(3, 0), Position::new(4, 1))
        );

        // Selection ending at column 0 copies the previous line and keeps the
        // selection anchored to the same coordinates on copy up.
        let mut t = doc("first\nsecond");
        t.set_selection(Position::new(1, 0), Position::new(0, 0));
        assert!(t.copy_lines(false));
        assert_eq!(t.text(), "first\nfirst\nsecond");
        assert_eq!(
            t.selection,
            Selection::between(Position::new(1, 0), Position::new(0, 0))
        );

        // Duplicating an empty line inserts one blank line and follows it.
        let mut e = doc("a\n\nb");
        e.set_cursor(Position::new(1, 0), false);
        assert!(e.copy_lines(true));
        assert_eq!(e.text(), "a\n\n\nb");
        assert_eq!(e.cursor(), Position::new(2, 0));

        let mut up = doc("a\n\nb");
        up.set_cursor(Position::new(1, 0), false);
        assert!(up.copy_lines(false));
        assert_eq!(up.text(), "a\n\n\nb");
        assert_eq!(up.cursor(), Position::new(1, 0));
    }

    #[test]
    fn delete_lines_multi_merges_ranges_and_tracks_cursors() {
        let mut d = doc("a\nb\nc\nd\ne\nf\n");
        let mut states = vec![
            Selection::new(Position::new(1, 1)),
            Selection::new(Position::new(2, 2)),
            Selection::new(Position::new(4, 0)),
        ];
        assert!(d.delete_lines_multi(&mut states));
        assert_eq!(d.text(), "a\nd\nf\n");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(1, 1)),
                Selection::new(Position::new(2, 0)),
            ]
        );
        assert_eq!(d.selection, states[0]);
        assert!(d.undo());
        assert_eq!(d.text(), "a\nb\nc\nd\ne\nf\n");

        // A multi-line selection ending at column 0 excludes its last line,
        // and deleting the last content line removes the preceding newline.
        let mut d = doc("a\nb\nc\nd");
        let mut states = vec![Selection::between(
            Position::new(0, 0),
            Position::new(2, 0),
        )];
        assert!(d.delete_lines_multi(&mut states));
        assert_eq!(d.text(), "c\nd");
        assert_eq!(states, vec![Selection::new(Position::new(0, 0))]);

        let mut last = doc("a\nb\nc");
        let mut states = vec![Selection::new(Position::new(2, 1))];
        assert!(last.delete_lines_multi(&mut states));
        assert_eq!(last.text(), "a\nb");
        // The deleted line's cursor column is preserved and clamped to the
        // previous line's end, matching VS Code's positionColumn handling.
        assert_eq!(states, vec![Selection::new(Position::new(1, 1))]);

        // Overlapping and adjacent ranges merge, keeping the first sorted
        // operation's cursor column, and the primary selection keeps its
        // role when it appears later in the output order.
        let mut overlap = doc("one\ntwo\nthree\nfour");
        let mut states = vec![
            Selection::new(Position::new(2, 1)),
            Selection::new(Position::new(0, 2)),
            Selection::new(Position::new(1, 1)),
        ];
        assert!(overlap.delete_lines_multi(&mut states));
        assert_eq!(overlap.text(), "four");
        assert_eq!(states, vec![Selection::new(Position::new(0, 2))]);

        // An empty document cannot delete any lines.
        let mut empty = doc("");
        let mut states = vec![Selection::new(Position::new(0, 0))];
        assert!(!empty.delete_lines_multi(&mut states));
        assert_eq!(empty.text(), "");
    }

    #[test]
    fn move_lines_multi_moves_each_cursor_block_atomically() {
        let mut d = doc("a\nb\nc\nd\ne\n");
        let mut states = vec![
            Selection::new(Position::new(0, 0)),
            Selection::new(Position::new(2, 0)),
        ];
        assert!(d.move_lines_multi(&mut states, true));
        assert_eq!(d.text(), "b\na\nd\nc\ne\n");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(1, 0)),
                Selection::new(Position::new(3, 0)),
            ]
        );
        assert_eq!(d.selection, states[0]);
        assert!(d.undo());
        assert_eq!(d.text(), "a\nb\nc\nd\ne\n");
        assert_eq!(d.selection, Selection::new(Position::new(0, 0)));

        // Upward moves skip a top-boundary selection while moving the rest.
        let mut up = doc("a\nb\nc\nd");
        let mut states = vec![
            Selection::new(Position::new(0, 0)),
            Selection::new(Position::new(2, 1)),
        ];
        assert!(up.move_lines_multi(&mut states, false));
        assert_eq!(up.text(), "a\nc\nb\nd");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(0, 0)),
                Selection::new(Position::new(1, 1)),
            ]
        );

        // A multi-line selection ending at column 0 carries its extra end
        // line through the move.
        let mut trailing = doc("foo;\n\nfoo: {\n}");
        let mut states = vec![Selection::between(
            Position::new(0, 0),
            Position::new(2, 0),
        )];
        assert!(trailing.move_lines_multi(&mut states, true));
        assert_eq!(trailing.text(), "foo: {\nfoo;\n\n}");
        assert_eq!(
            states,
            vec![Selection::between(
                Position::new(1, 0),
                Position::new(3, 0)
            )]
        );

        // Empty lines swap their content with the adjacent line while the
        // cursor follows the empty slot.
        let mut empty = doc("a\n\nb");
        let mut states = vec![Selection::new(Position::new(1, 0))];
        assert!(empty.move_lines_multi(&mut states, true));
        assert_eq!(empty.text(), "a\nb\n");
        assert_eq!(states, vec![Selection::new(Position::new(2, 0))]);
    }

    #[test]
    fn copy_lines_multi_copies_and_dedupes_adjacent_boundaries() {
        let mut d = doc("a\nb\nc\nd\n");
        let mut states = vec![
            Selection::new(Position::new(0, 0)),
            Selection::new(Position::new(2, 1)),
        ];
        assert!(d.copy_lines_multi(&mut states, true));
        assert_eq!(d.text(), "a\na\nb\nc\nc\nd\n");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(1, 0)),
                Selection::new(Position::new(4, 1)),
            ]
        );
        assert!(d.undo());
        assert_eq!(d.text(), "a\nb\nc\nd\n");
        assert_eq!(d.selection, Selection::new(Position::new(0, 0)));

        // Copying up keeps a cursor on the duplicated block's coordinates.
        let mut up = doc("a\nb\nc");
        let mut states = vec![Selection::new(Position::new(1, 1))];
        assert!(up.copy_lines_multi(&mut states, false));
        assert_eq!(up.text(), "a\nb\nb\nc");
        assert_eq!(states, vec![Selection::new(Position::new(1, 1))]);

        // A selection ending at column 0 copies the previous line only, and
        // the end column-0 offset grows to include the following line after
        // copying down.
        let mut trailing = doc("first\nsecond\nthird");
        let mut states = vec![Selection::new(Position::new(1, 2))];
        assert!(trailing.copy_lines_multi(&mut states, true));
        assert_eq!(trailing.text(), "first\nsecond\nsecond\nthird");
        assert_eq!(states, vec![Selection::new(Position::new(2, 2))]);

        // Adjacent selections that share a boundary line only copy it once.
        let mut adjacent = doc("a\nb\nc");
        let mut states = vec![
            Selection::between(Position::new(0, 0), Position::new(1, 0)),
            Selection::new(Position::new(1, 0)),
        ];
        assert!(adjacent.copy_lines_multi(&mut states, true));
        assert_eq!(adjacent.text(), "a\na\nb\nc");
        assert_eq!(
            states,
            vec![
                Selection::between(Position::new(1, 0), Position::new(2, 0)),
                Selection::new(Position::new(2, 0)),
            ]
        );
    }

    #[test]
    fn insert_line_multi_inserts_around_every_cursor_atomically() {
        let mut d = TextDocument::from_text(
            Some(PathBuf::from("a.rs")),
            "let a = 1;\nlet b = 2;\n",
        );
        let mut states = vec![
            Selection::new(Position::new(0, 3)),
            Selection::new(Position::new(1, 3)),
        ];
        d.set_selection(states[0].anchor, states[0].cursor);
        assert!(d.insert_line_multi(&mut states, false));
        assert_eq!(d.text(), "let a = 1;\n\nlet b = 2;\n\n");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(1, 0)),
                Selection::new(Position::new(3, 0)),
            ]
        );
        assert!(d.undo());
        assert_eq!(d.text(), "let a = 1;\nlet b = 2;\n");
        assert_eq!(d.selection, Selection::new(Position::new(0, 3)));

        // Inserting above the first line and a later line keeps each cursor on
        // the line it inserted.
        let mut above = doc("a\nb");
        let mut states = vec![
            Selection::new(Position::new(0, 0)),
            Selection::new(Position::new(1, 0)),
        ];
        above.set_selection(states[0].anchor, states[0].cursor);
        assert!(above.insert_line_multi(&mut states, true));
        assert_eq!(above.text(), "\na\n\nb");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(0, 0)),
                Selection::new(Position::new(2, 0)),
            ]
        );

        // Two cursors on the same line share one inserted line.
        let mut shared = doc("foo\nbar");
        let mut states = vec![
            Selection::new(Position::new(1, 1)),
            Selection::new(Position::new(1, 3)),
        ];
        assert!(shared.insert_line_multi(&mut states, true));
        assert_eq!(shared.text(), "foo\n\nbar");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(1, 0)),
                Selection::new(Position::new(1, 0)),
            ]
        );
    }

    #[test]
    fn duplicate_selection_multi_duplicates_each_range_and_empty_line() {
        let mut d = doc("foo bar foo bar");
        let mut states = vec![
            Selection::between(Position::new(0, 0), Position::new(0, 3)),
            Selection::between(Position::new(0, 8), Position::new(0, 11)),
        ];
        d.set_selection(states[0].anchor, states[0].cursor);
        assert!(d.duplicate_selection_multi(&mut states));
        assert_eq!(d.text(), "foofoo bar foofoo bar");
        assert_eq!(
            states,
            vec![
                Selection::between(Position::new(0, 3), Position::new(0, 6)),
                Selection::between(Position::new(0, 14), Position::new(0, 17)),
            ]
        );
        assert!(d.undo());
        assert_eq!(d.text(), "foo bar foo bar");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 3))
        );

        // Empty cursors duplicate their lines below.
        let mut lines = doc("a\nb\nc");
        let mut states = vec![
            Selection::new(Position::new(0, 0)),
            Selection::new(Position::new(2, 0)),
        ];
        assert!(lines.duplicate_selection_multi(&mut states));
        assert_eq!(lines.text(), "a\na\nb\nc\nc");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(1, 0)),
                Selection::new(Position::new(4, 0)),
            ]
        );
    }

    #[test]
    fn transpose_multi_transposes_each_cursor_and_skips_overlap() {
        let mut d = doc("ab\ncd");
        let mut states = vec![
            Selection::new(Position::new(0, 1)),
            Selection::new(Position::new(1, 1)),
        ];
        d.set_selection(states[0].anchor, states[0].cursor);
        assert!(d.transpose_multi(&mut states));
        assert_eq!(d.text(), "ba\ndc");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(0, 2)),
                Selection::new(Position::new(1, 2)),
            ]
        );

        let mut overlap = doc("abc");
        let mut states = vec![
            Selection::new(Position::new(0, 1)),
            Selection::new(Position::new(0, 2)),
        ];
        assert!(overlap.transpose_multi(&mut states));
        assert_eq!(overlap.text(), "bac");
        assert_eq!(states[1], Selection::new(Position::new(0, 2)));
    }

    #[test]
    fn delete_all_left_and_right_multi_edit_every_selection() {
        let mut left = doc("one\ntwo\nthree");
        let mut states = vec![
            Selection::new(Position::new(0, 2)),
            Selection::new(Position::new(2, 3)),
        ];
        left.set_selection(states[0].anchor, states[0].cursor);
        assert!(left.delete_all_left_multi(&mut states));
        assert_eq!(left.text(), "e\ntwo\nee");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(0, 0)),
                Selection::new(Position::new(2, 0)),
            ]
        );
        assert!(left.undo());
        assert_eq!(left.text(), "one\ntwo\nthree");

        let mut right = doc("one\ntwo\nthree");
        let mut states = vec![
            Selection::new(Position::new(0, 1)),
            Selection::new(Position::new(1, 1)),
        ];
        right.set_selection(states[0].anchor, states[0].cursor);
        assert!(right.delete_all_right_multi(&mut states));
        assert_eq!(right.text(), "o\nt\nthree");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(0, 1)),
                Selection::new(Position::new(1, 1)),
            ]
        );

        // Overlapping same-line deletions merge into their union.
        let mut same_left = doc("abcdef");
        let mut states = vec![
            Selection::new(Position::new(0, 2)),
            Selection::new(Position::new(0, 4)),
        ];
        same_left.set_selection(states[0].anchor, states[0].cursor);
        assert!(same_left.delete_all_left_multi(&mut states));
        assert_eq!(same_left.text(), "ef");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(0, 0)),
                Selection::new(Position::new(0, 0)),
            ]
        );
        assert!(same_left.undo());
        assert_eq!(same_left.text(), "abcdef");

        let mut same_right = doc("abcdef");
        let mut states = vec![
            Selection::new(Position::new(0, 2)),
            Selection::new(Position::new(0, 4)),
        ];
        same_right.set_selection(states[0].anchor, states[0].cursor);
        assert!(same_right.delete_all_right_multi(&mut states));
        assert_eq!(same_right.text(), "ab");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(0, 2)),
                Selection::new(Position::new(0, 2)),
            ]
        );
    }

    #[test]
    fn selection_plans_multi_orders_boundary_edits_and_rejects_invalid() {
        let mut d = doc("abc");
        let mut states = vec![
            Selection::new(Position::new(0, 0)),
            Selection::new(Position::new(0, 0)),
        ];
        let replacement = SelectionEditPlan {
            edits: vec![(
                Position::new(0, 0),
                Position::new(0, 1),
                "X".to_string(),
            )],
            selection_after: Selection::new(Position::new(0, 1)),
        };
        let insertion = SelectionEditPlan {
            edits: vec![(
                Position::new(0, 0),
                Position::new(0, 0),
                "I".to_string(),
            )],
            selection_after: Selection::new(Position::new(0, 1)),
        };
        assert!(d.apply_selection_plans_multi(
            &mut states,
            vec![Some(replacement), Some(insertion)]
        ));
        assert_eq!(d.text(), "IXbc");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(0, 2)),
                Selection::new(Position::new(0, 1)),
            ]
        );

        // Invalid intra-plan overlap is skipped without mutating the buffer.
        let mut invalid = doc("abcdef");
        let mut states = vec![Selection::new(Position::new(0, 0))];
        let bad = SelectionEditPlan {
            edits: vec![
                (
                    Position::new(0, 0),
                    Position::new(0, 3),
                    String::new(),
                ),
                (
                    Position::new(0, 2),
                    Position::new(0, 5),
                    String::new(),
                ),
            ],
            selection_after: Selection::new(Position::new(0, 0)),
        };
        assert!(!invalid.apply_selection_plans_multi(&mut states, vec![Some(bad)]));
        assert_eq!(invalid.text(), "abcdef");
    }

    #[test]
    fn transform_case_multi_shares_words_and_keeps_each_cursor() {
        let mut d = doc("foo foo foo");
        let mut states = vec![
            Selection::new(Position::new(0, 1)),
            Selection::new(Position::new(0, 5)),
        ];
        d.set_selection(states[0].anchor, states[0].cursor);
        assert!(d.transform_case_multi(&mut states, CaseTransform::Upper));
        assert_eq!(d.text(), "FOO FOO foo");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(0, 1)),
                Selection::new(Position::new(0, 5)),
            ]
        );
        assert!(d.undo());
        assert_eq!(d.text(), "foo foo foo");

        // Two cursors inside the same word transform it once and both map.
        let mut shared = doc("foo");
        let mut states = vec![
            Selection::new(Position::new(0, 1)),
            Selection::new(Position::new(0, 2)),
        ];
        assert!(shared.transform_case_multi(&mut states, CaseTransform::Upper));
        assert_eq!(shared.text(), "FOO");
        assert_eq!(
            states,
            vec![
                Selection::new(Position::new(0, 1)),
                Selection::new(Position::new(0, 2)),
            ]
        );
    }

    #[test]
    fn toggle_block_comment_multi_adds_and_removes_each_selection() {
        let mut d = TextDocument::from_text(
            Some(PathBuf::from("a.rs")),
            "alpha beta\ngamma delta",
        );
        let mut states = vec![
            Selection::between(Position::new(0, 0), Position::new(0, 5)),
            Selection::between(Position::new(1, 6), Position::new(1, 11)),
        ];
        d.set_selection(states[0].anchor, states[0].cursor);
        assert!(d.toggle_block_comment_multi(&mut states));
        assert_eq!(d.text(), "/* alpha */ beta\ngamma /* delta */");
        assert_eq!(
            states,
            vec![
                Selection::between(Position::new(0, 3), Position::new(0, 8)),
                Selection::between(Position::new(1, 9), Position::new(1, 14)),
            ]
        );
        assert!(d.undo());
        assert_eq!(d.text(), "alpha beta\ngamma delta");

        assert!(d.redo());
        assert!(d.toggle_block_comment_multi(&mut states));
        assert_eq!(d.text(), "alpha beta\ngamma delta");
        assert_eq!(
            states,
            vec![
                Selection::between(Position::new(0, 0), Position::new(0, 5)),
                Selection::between(Position::new(1, 6), Position::new(1, 11)),
            ]
        );

        let mut plain = doc("hello");
        let mut states = [Selection::new(Position::new(0, 1))];
        assert!(!plain.toggle_block_comment_multi(&mut states));
    }

    #[test]
    fn moving_and_copying_lines_is_one_undo_step() {
        let mut d = doc("a\nb\nc");
        d.set_selection(Position::new(0, 1), Position::new(1, 1));
        assert!(!d.move_lines(false));
        assert!(d.move_lines(true));
        assert_eq!(d.text(), "c\na\nb");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(1, 1), Position::new(2, 1))
        );
        assert!(d.undo());
        assert_eq!(d.text(), "a\nb\nc");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 1), Position::new(1, 1))
        );
        assert!(d.redo());
        assert_eq!(d.text(), "c\na\nb");
        assert!(d.undo());

        d.set_cursor(Position::new(1, 1), false);
        assert!(d.copy_lines(true));
        assert_eq!(d.text(), "a\nb\nb\nc");
        assert_eq!(d.cursor(), Position::new(2, 1));
        assert!(d.undo());
        assert_eq!(d.text(), "a\nb\nc");
        assert_eq!(d.cursor(), Position::new(1, 1));
        assert!(d.redo());
        assert_eq!(d.text(), "a\nb\nb\nc");
    }

    #[test]
    fn duplicate_selection_matches_vscode() {
        // Empty selection duplicates the current line downward.
        let mut d = doc("first\nsecond line\nthird line");
        d.set_cursor(Position::new(1, 1), false);
        assert!(d.duplicate_selection());
        assert_eq!(
            d.text(),
            "first\nsecond line\nsecond line\nthird line"
        );
        assert_eq!(d.cursor(), Position::new(2, 1));

        // Non-empty selection duplicates only the selected text inline and
        // leaves the duplicate selected.
        let mut s = doc("first\nsecond line\nthird line");
        s.set_selection(Position::new(1, 0), Position::new(1, 3));
        assert!(s.duplicate_selection());
        assert_eq!(s.text(), "first\nsecsecond line\nthird line");
        assert_eq!(
            s.selection,
            Selection::between(Position::new(1, 3), Position::new(1, 6))
        );

        // A reversed selection still yields a forward duplicate selection.
        let mut r = doc("abcd");
        r.set_selection(Position::new(0, 4), Position::new(0, 1));
        assert!(r.duplicate_selection());
        assert_eq!(r.text(), "abcdbcd");
        assert_eq!(
            r.selection,
            Selection::between(Position::new(0, 4), Position::new(0, 7))
        );

        // Multi-line selection duplicates across lines.
        let mut m = doc("alpha\nbeta");
        m.set_selection(Position::new(0, 3), Position::new(1, 2));
        assert!(m.duplicate_selection());
        assert_eq!(m.text(), "alpha\nbeha\nbeta");
        assert_eq!(
            m.selection,
            Selection::between(Position::new(1, 2), Position::new(2, 2))
        );
    }

    #[test]
    fn duplicate_selection_is_one_undo_step() {
        let mut d = doc("hello world");
        d.set_selection(Position::new(0, 0), Position::new(0, 5));
        assert!(d.duplicate_selection());
        assert_eq!(d.text(), "hellohello world");
        assert!(d.undo());
        assert_eq!(d.text(), "hello world");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 5))
        );
        assert!(d.redo());
        assert_eq!(d.text(), "hellohello world");
    }

    #[test]
    fn transpose_matches_vscode() {
        // Mirrors VS Code's TransposeAction test.
        let mut d = doc("hello world\n\n\n   ");
        d.set_cursor(Position::new(0, 0), false);
        assert!(d.transpose());
        assert_eq!(d.line_owned(0), "hello world");
        assert_eq!(d.cursor(), Position::new(0, 1));

        d.set_cursor(Position::new(0, 5), false);
        assert!(d.transpose());
        assert_eq!(d.line_owned(0), "hell oworld");
        assert_eq!(d.cursor(), Position::new(0, 6));

        d.set_cursor(Position::new(0, 11), false);
        assert!(d.transpose());
        assert_eq!(d.line_owned(0), "hell oworl");
        assert_eq!(d.line_owned(1), "d");
        assert_eq!(d.cursor(), Position::new(1, 1));

        d.set_cursor(Position::new(2, 0), false);
        assert!(d.transpose());
        assert_eq!(d.line_owned(2), "");
        assert_eq!(d.line_owned(3), "   ");
        assert_eq!(d.cursor(), Position::new(3, 0));

        d.set_cursor(Position::new(3, 1), false);
        assert!(d.transpose());
        assert_eq!(d.line_owned(3), "   ");
        assert_eq!(d.cursor(), Position::new(3, 2));

        // Mirrors upstream fix #16633.
        let mut f = doc("\n\nhello\nworld\n\nhello world\n\nhello world");
        f.set_cursor(Position::new(0, 0), false);
        assert!(f.transpose());
        assert_eq!(f.line_owned(1), "");
        assert_eq!(f.cursor(), Position::new(1, 0));

        f.set_cursor(Position::new(2, 5), false);
        assert!(f.transpose());
        assert_eq!(f.line_owned(3), "oworld");
        assert_eq!(f.cursor(), Position::new(3, 1));

        f.set_cursor(Position::new(5, 11), false);
        assert!(f.transpose());
        assert_eq!(f.line_owned(6), "d");
        assert_eq!(f.cursor(), Position::new(6, 1));

        // Transposing at the end of the last line is a no-op.
        let mut end = doc("hello world");
        end.set_cursor(Position::new(0, 11), false);
        assert!(!end.transpose());
        assert_eq!(end.text(), "hello world");
        assert_eq!(end.cursor(), Position::new(0, 11));

        // Non-empty selections are skipped.
        let mut sel = doc("hello world");
        sel.set_selection(Position::new(0, 0), Position::new(0, 5));
        assert!(!sel.transpose());
        assert_eq!(sel.text(), "hello world");
    }

    #[test]
    fn transpose_handles_unicode_and_is_one_undo_step() {
        let mut d = doc("a😀b");
        d.set_cursor(Position::new(0, 1), false);
        assert!(d.transpose());
        assert_eq!(d.text(), "😀ab");
        assert_eq!(d.cursor(), Position::new(0, 2));
        assert!(d.undo());
        assert_eq!(d.text(), "a😀b");
        assert_eq!(d.cursor(), Position::new(0, 1));
    }

    #[test]
    fn delete_all_left_matches_vscode() {
        // Cursor in the middle of a line deletes the line prefix.
        let mut d = doc("one\ntwo\nthree");
        d.set_cursor(Position::new(0, 1), false);
        assert!(d.delete_all_left());
        assert_eq!(d.text(), "ne\ntwo\nthree");
        assert_eq!(d.cursor(), Position::new(0, 0));

        // Column zero joins with the previous line.
        let mut j = doc("one\ntwo\nthree");
        j.set_cursor(Position::new(1, 0), false);
        assert!(j.delete_all_left());
        assert_eq!(j.text(), "onetwo\nthree");
        assert_eq!(j.cursor(), Position::new(0, 3));

        // Column zero on the first line is a no-op.
        let mut first = doc("one");
        first.set_cursor(Position::new(0, 0), false);
        assert!(!first.delete_all_left());
        assert_eq!(first.text(), "one");

        // A non-empty selection deletes from the start of its first line
        // through its end column.
        let mut s = doc("hello\nworld");
        s.set_selection(Position::new(0, 1), Position::new(1, 2));
        assert!(s.delete_all_left());
        assert_eq!(s.text(), "rld");
        assert_eq!(s.cursor(), Position::new(0, 0));

        let mut r = doc("hello\nworld");
        r.set_selection(Position::new(1, 2), Position::new(0, 1));
        assert!(r.delete_all_left());
        assert_eq!(r.text(), "rld");
        assert_eq!(r.cursor(), Position::new(0, 0));
    }

    #[test]
    fn delete_all_right_matches_vscode() {
        // Empty document is a no-op.
        let mut empty = doc("");
        assert!(!empty.delete_all_right());
        assert_eq!(empty.text(), "");

        // Non-empty selections are deleted exactly.
        let mut s = doc("hello\nworld");
        s.set_selection(Position::new(0, 1), Position::new(0, 4));
        assert!(s.delete_all_right());
        assert_eq!(s.text(), "ho\nworld");
        assert_eq!(s.cursor(), Position::new(0, 1));

        s.set_selection(Position::new(0, 0), Position::new(1, 3));
        assert!(s.delete_all_right());
        assert_eq!(s.text(), "ld");
        assert_eq!(s.cursor(), Position::new(0, 0));

        s.set_selection(Position::new(0, 0), Position::new(0, 2));
        assert!(s.delete_all_right());
        assert_eq!(s.text(), "");
        assert_eq!(s.cursor(), Position::new(0, 0));

        // Collapsed cursors delete to line end or join the next line.
        let mut d = doc("hello\nworld");
        d.set_cursor(Position::new(0, 2), false);
        assert!(d.delete_all_right());
        assert_eq!(d.text(), "he\nworld");
        assert_eq!(d.cursor(), Position::new(0, 2));

        d.set_cursor(Position::new(1, 0), false);
        assert!(d.delete_all_right());
        assert_eq!(d.text(), "he\n");
        assert_eq!(d.cursor(), Position::new(1, 0));

        let mut join = doc("hello\nworld");
        join.set_cursor(Position::new(0, 5), false);
        assert!(join.delete_all_right());
        assert_eq!(join.text(), "helloworld");
        assert_eq!(join.cursor(), Position::new(0, 5));
        assert!(join.delete_all_right());
        assert_eq!(join.text(), "hello");
        assert_eq!(join.cursor(), Position::new(0, 5));
        assert!(!join.delete_all_right());
        assert_eq!(join.text(), "hello");
        assert_eq!(join.cursor(), Position::new(0, 5));

        // Reversed selection uses its normalized range.
        let mut r = doc("hello");
        r.set_selection(Position::new(0, 4), Position::new(0, 1));
        assert!(r.delete_all_right());
        assert_eq!(r.text(), "ho");
        assert_eq!(r.cursor(), Position::new(0, 1));
    }

    #[test]
    fn delete_all_left_and_right_are_one_undo_step() {
        let mut left = doc("one\ntwo");
        left.set_cursor(Position::new(1, 2), false);
        assert!(left.delete_all_left());
        assert_eq!(left.text(), "one\no");
        assert!(left.undo());
        assert_eq!(left.text(), "one\ntwo");
        assert_eq!(left.selection, Selection::new(Position::new(1, 2)));
        assert!(left.redo());
        assert_eq!(left.text(), "one\no");

        let mut right = doc("one\ntwo");
        right.set_cursor(Position::new(0, 1), false);
        assert!(right.delete_all_right());
        assert_eq!(right.text(), "o\ntwo");
        assert!(right.undo());
        assert_eq!(right.text(), "one\ntwo");
        assert_eq!(right.selection, Selection::new(Position::new(0, 1)));
        assert!(right.redo());
        assert_eq!(right.text(), "o\ntwo");
    }

    #[test]
    fn insert_line_above_and_below_match_vscode() {
        // Cursor on line 1 inserts a blank first line and lands on it.
        let mut d = doc("First line\nSecond line\nThird line");
        d.set_cursor(Position::new(0, 3), false);
        assert!(d.insert_line_above());
        assert_eq!(d.text(), "\nFirst line\nSecond line\nThird line");
        assert_eq!(d.cursor(), Position::new(0, 0));

        // Cursor on lines 2 and 3 inserts the blank line above that line.
        let mut b = doc("First line\nSecond line\nThird line");
        b.set_cursor(Position::new(1, 3), false);
        assert!(b.insert_line_above());
        assert_eq!(b.text(), "First line\n\nSecond line\nThird line");
        assert_eq!(b.cursor(), Position::new(1, 0));

        let mut c = doc("First line\nSecond line\nThird line");
        c.set_cursor(Position::new(2, 3), false);
        assert!(c.insert_line_above());
        assert_eq!(c.text(), "First line\nSecond line\n\nThird line");
        assert_eq!(c.cursor(), Position::new(2, 0));

        // Insert below on each line places the cursor on the new blank line.
        let mut a1 = doc("First line\nSecond line\nThird line");
        a1.set_cursor(Position::new(0, 3), false);
        assert!(a1.insert_line_below());
        assert_eq!(a1.text(), "First line\n\nSecond line\nThird line");
        assert_eq!(a1.cursor(), Position::new(1, 0));

        let mut a2 = doc("First line\nSecond line\nThird line");
        a2.set_cursor(Position::new(1, 3), false);
        assert!(a2.insert_line_below());
        assert_eq!(a2.text(), "First line\nSecond line\n\nThird line");
        assert_eq!(a2.cursor(), Position::new(2, 0));

        let mut a3 = doc("First line\nSecond line\nThird line");
        a3.set_cursor(Position::new(2, 3), false);
        assert!(a3.insert_line_below());
        assert_eq!(a3.text(), "First line\nSecond line\nThird line\n");
        assert_eq!(a3.cursor(), Position::new(3, 0));
    }

    #[test]
    fn insert_line_uses_auto_indent_and_one_undo_step() {
        // Insert above the body line follows the opening brace indent rule.
        let mut r = doc("fn main() {\n    let x = 1;\n}");
        r.set_cursor(Position::new(1, 6), false);
        assert!(r.insert_line_above());
        assert_eq!(r.text(), "fn main() {\n    \n    let x = 1;\n}");
        assert_eq!(r.cursor(), Position::new(1, 4));

        // Insert below the opening brace indents the new line as well.
        let mut b = doc("fn main() {\n    let x = 1;\n}");
        b.set_cursor(Position::new(0, 5), false);
        assert!(b.insert_line_below());
        assert_eq!(b.text(), "fn main() {\n    \n    let x = 1;\n}");
        assert_eq!(b.cursor(), Position::new(1, 4));

        // First-line insert is a literal newline without re-indenting.
        let mut top = doc("    indented\nx");
        top.set_cursor(Position::new(0, 2), false);
        assert!(top.insert_line_above());
        assert_eq!(top.text(), "\n    indented\nx");
        assert_eq!(top.cursor(), Position::new(0, 0));

        // Undo restores the original selection, and the whole insert is one
        // undo entry.
        let mut u = doc("one\ntwo");
        let original = Selection::between(Position::new(1, 1), Position::new(1, 3));
        u.set_selection(original.anchor, original.cursor);
        assert!(u.insert_line_above());
        assert_eq!(u.text(), "one\n\ntwo");
        assert!(u.undo());
        assert_eq!(u.text(), "one\ntwo");
        assert_eq!(u.selection, original);
        assert!(u.redo());
        assert_eq!(u.text(), "one\n\ntwo");
    }

    #[test]
    fn delete_duplicate_lines_matches_vscode() {
        // Selected line range keeps first occurrences in order and selects the
        // deduplicated result.
        let mut d = doc("alpha\nbeta\nbeta\nbeta\nalpha\nomicron");
        d.set_selection(Position::new(0, 2), Position::new(5, 3));
        assert!(d.delete_duplicate_lines());
        assert_eq!(d.text(), "alpha\nbeta\nomicron");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(2, 7))
        );

        // Single-line selection applies to the whole document and keeps the
        // selection.
        let mut w = doc("alpha\nbeta\nbeta\nomicron\nalpha");
        w.set_selection(Position::new(1, 0), Position::new(1, 2));
        assert!(w.delete_duplicate_lines());
        assert_eq!(w.text(), "alpha\nbeta\nomicron");
        assert_eq!(
            w.selection,
            Selection::between(Position::new(1, 0), Position::new(1, 2))
        );

        // Duplicates outside the selected range are left untouched.
        let mut m = doc("x\na\nx\na\nx");
        m.set_selection(Position::new(1, 0), Position::new(3, 1));
        assert!(m.delete_duplicate_lines());
        assert_eq!(m.text(), "x\na\nx\nx");
        assert_eq!(
            m.selection,
            Selection::between(Position::new(1, 0), Position::new(2, 1))
        );
        let mut m2 = doc("x\na\na\na\nx");
        m2.set_selection(Position::new(1, 0), Position::new(3, 1));
        assert!(m2.delete_duplicate_lines());
        assert_eq!(m2.text(), "x\na\nx");
        assert_eq!(
            m2.selection,
            Selection::between(Position::new(1, 0), Position::new(1, 1))
        );

        // No-op on empty buffers and buffers without duplicate lines.
        let mut empty = doc("");
        assert!(!empty.delete_duplicate_lines());
        let mut unique = doc("a\nb\nc");
        assert!(!unique.delete_duplicate_lines());
        assert_eq!(unique.text(), "a\nb\nc");
    }

    #[test]
    fn delete_duplicate_lines_is_one_undo_step() {
        let mut d = doc("a\nb\nb\nc");
        let original = Selection::between(Position::new(0, 0), Position::new(3, 1));
        d.set_selection(original.anchor, original.cursor);
        assert!(d.delete_duplicate_lines());
        assert_eq!(d.text(), "a\nb\nc");
        assert!(d.undo());
        assert_eq!(d.text(), "a\nb\nb\nc");
        assert_eq!(d.selection, original);
        assert!(d.redo());
        assert_eq!(d.text(), "a\nb\nc");
    }

    #[test]
    fn sort_lines_ascending_and_descending_match_vscode() {
        let mut up = doc("omicron\nbeta\nalpha");
        up.set_selection(Position::new(0, 0), Position::new(2, 4));
        assert!(up.sort_lines(false));
        assert_eq!(up.text(), "alpha\nbeta\nomicron");
        assert_eq!(
            up.selection,
            Selection::between(Position::new(0, 0), Position::new(2, 6))
        );

        let mut down = doc("alpha\nbeta\nomicron");
        down.set_selection(Position::new(0, 0), Position::new(2, 6));
        assert!(down.sort_lines(true));
        assert_eq!(down.text(), "omicron\nbeta\nalpha");
        assert_eq!(
            down.selection,
            Selection::between(Position::new(0, 0), Position::new(2, 4))
        );

        // A trailing selection column 0 excludes that line from sorting.
        let mut partial = doc("first\nsecond line\nthird line\nfourth line\nfifth");
        partial.set_selection(Position::new(0, 0), Position::new(4, 0));
        assert!(partial.sort_lines(false));
        assert_eq!(
            partial.text(),
            "first\nfourth line\nsecond line\nthird line\nfifth"
        );
        assert_eq!(
            partial.selection,
            Selection::between(Position::new(0, 0), Position::new(4, 0))
        );

        // Two-line sort maps the selection endpoints by offset into the
        // replacement, matching VS Code's tracked selection.
        let mut two = doc("first\nsecond line\nthird line\nfourth line\nfifth");
        two.set_selection(Position::new(2, 2), Position::new(3, 1));
        assert!(two.sort_lines(false));
        assert_eq!(
            two.text(),
            "first\nsecond line\nfourth line\nthird line\nfifth"
        );
        assert_eq!(
            two.selection,
            Selection::between(Position::new(2, 2), Position::new(3, 0))
        );

        // A single-line selection applies to the whole document.
        let mut whole = doc("omicron\nbeta\nalpha");
        whole.set_selection(Position::new(1, 0), Position::new(1, 2));
        assert!(whole.sort_lines(false));
        assert_eq!(whole.text(), "alpha\nbeta\nomicron");
        assert_eq!(
            whole.selection,
            Selection::between(Position::new(0, 0), Position::new(2, 7))
        );

        // Case-insensitive primary order with lowercase before uppercase.
        let mut mixed = doc("b\nA\na\nB");
        mixed.set_selection(Position::new(0, 0), Position::new(3, 1));
        assert!(mixed.sort_lines(false));
        assert_eq!(mixed.text(), "a\nA\nb\nB");

        // Not enough complete lines or already sorted is a no-op.
        let mut noop = doc("b\na");
        noop.set_selection(Position::new(0, 0), Position::new(1, 0));
        assert!(!noop.sort_lines(false));
        assert_eq!(noop.text(), "b\na");
        let mut sorted = doc("a\nb\nc");
        sorted.set_selection(Position::new(0, 0), Position::new(2, 1));
        assert!(!sorted.sort_lines(false));
        assert_eq!(sorted.text(), "a\nb\nc");
    }

    #[test]
    fn sort_lines_is_one_undo_step() {
        let mut d = doc("c\na\nb");
        let original = Selection::between(Position::new(0, 0), Position::new(2, 1));
        d.set_selection(original.anchor, original.cursor);
        assert!(d.sort_lines(false));
        assert_eq!(d.text(), "a\nb\nc");
        assert!(d.undo());
        assert_eq!(d.text(), "c\na\nb");
        assert_eq!(d.selection, original);
        assert!(d.redo());
        assert_eq!(d.text(), "a\nb\nc");
    }

    #[test]
    fn join_lines_matches_vscode_whitespace_and_selections() {
        // Mirrors VS Code's JoinLinesAction whitespace/selection test.
        let text = "hello\nworld\nhello \nworld\nhello\t\t\n\tworld\nhello   \n\tworld\n\n\nhello world";
        let mut d = doc(text);

        d.set_cursor(Position::new(0, 1), false);
        assert!(d.join_lines());
        assert_eq!(d.line_owned(0), "hello world");
        assert_eq!(d.selection, Selection::new(Position::new(0, 5)));

        d.set_cursor(Position::new(1, 1), false);
        assert!(d.join_lines());
        assert_eq!(d.line_owned(1), "hello world");
        assert_eq!(d.selection, Selection::new(Position::new(1, 6)));

        d.set_cursor(Position::new(2, 1), false);
        assert!(d.join_lines());
        assert_eq!(d.line_owned(2), "hello world");
        assert_eq!(d.selection, Selection::new(Position::new(2, 6)));

        d.set_selection(Position::new(3, 1), Position::new(4, 2));
        assert!(d.join_lines());
        assert_eq!(d.line_owned(3), "hello world");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(3, 1), Position::new(3, 7))
        );

        d.set_selection(Position::new(4, 0), Position::new(6, 2));
        assert!(d.join_lines());
        assert_eq!(d.line_owned(4), "hello world");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(4, 0), Position::new(4, 2))
        );
        assert_eq!(
            d.text(),
            "hello world\nhello world\nhello world\nhello world\nhello world"
        );
    }

    #[test]
    fn join_lines_single_line_selection_and_end_of_document() {
        // A single-line selection joins the whole current line and keeps the
        // selection columns.
        let mut s = doc("alpha\nbeta\ngamma");
        s.set_selection(Position::new(0, 1), Position::new(0, 3));
        assert!(s.join_lines());
        assert_eq!(s.text(), "alpha beta\ngamma");
        assert_eq!(
            s.selection,
            Selection::between(Position::new(0, 1), Position::new(0, 3))
        );

        // Joining on the last line only moves the cursor to the end and does
        // not dirty the buffer.
        let mut end = doc("hello\nworld");
        end.set_cursor(Position::new(1, 0), false);
        assert!(!end.join_lines());
        assert_eq!(end.text(), "hello\nworld");
        assert_eq!(end.selection, Selection::new(Position::new(1, 5)));
        assert!(!end.dirty);

        let mut empty = doc("");
        empty.set_cursor(Position::new(0, 0), false);
        assert!(!empty.join_lines());
        assert_eq!(empty.text(), "");
        assert_eq!(empty.selection, Selection::new(Position::new(0, 0)));
    }

    #[test]
    fn join_lines_pushes_undo_stop_and_is_one_undo_step() {
        let mut d = doc("hello\nworld");
        d.set_cursor(Position::new(0, 5), false);
        d.insert_text(" my dear");
        assert_eq!(d.text(), "hello my dear\nworld");
        assert!(d.join_lines());
        assert_eq!(d.text(), "hello my dear world");
        assert_eq!(d.selection, Selection::new(Position::new(0, 13)));
        assert!(d.undo());
        assert_eq!(d.text(), "hello my dear\nworld");
        assert_eq!(d.selection, Selection::new(Position::new(0, 13)));
    }

    #[test]
    fn reverse_lines_matches_vscode() {
        // Whole document by default.
        let mut whole = doc("alice\nbob\ncharlie");
        assert!(whole.reverse_lines());
        assert_eq!(whole.text(), "charlie\nbob\nalice");

        // Trailing empty line is excluded from the reversal.
        let mut trailing = doc("alice\nbob\ncharlie\n");
        assert!(trailing.reverse_lines());
        assert_eq!(trailing.text(), "charlie\nbob\nalice\n");

        // Cursor mapping follows the reversed line order.
        let mut cursor = doc("alice\nbob\ncharlie");
        cursor.set_cursor(Position::new(2, 2), false);
        assert!(cursor.reverse_lines());
        assert_eq!(cursor.cursor(), Position::new(0, 2));

        // Cursor on the excluded empty last line stays put.
        let mut last = doc("alice\nbob\ncharlie\n");
        last.set_cursor(Position::new(3, 0), false);
        assert!(last.reverse_lines());
        assert_eq!(last.text(), "charlie\nbob\nalice\n");
        assert_eq!(last.cursor(), Position::new(3, 0));

        // Reverses only the selected lines.
        let mut range = doc("line1\nline2\nline3\nline4\nline5");
        range.set_selection(Position::new(1, 0), Position::new(3, 5));
        assert!(range.reverse_lines());
        assert_eq!(range.text(), "line1\nline4\nline3\nline2\nline5");
        assert_eq!(
            range.selection,
            Selection::between(Position::new(3, 0), Position::new(1, 5))
        );

        // Partial selections preserve columns while swapping lines.
        let mut partial = doc("line1\nline2\nline3\nline4\nline5");
        partial.set_selection(Position::new(1, 2), Position::new(3, 2));
        assert!(partial.reverse_lines());
        assert_eq!(partial.text(), "line1\nline4\nline3\nline2\nline5");
        assert_eq!(
            partial.selection,
            Selection::between(Position::new(3, 2), Position::new(1, 2))
        );

        // A single-line selection applies to the whole document.
        let mut single = doc("line1\nline2\nline3");
        single.set_selection(Position::new(1, 0), Position::new(1, 5));
        assert!(single.reverse_lines());
        assert_eq!(single.text(), "line3\nline2\nline1");
        assert_eq!(
            single.selection,
            Selection::between(Position::new(1, 0), Position::new(1, 5))
        );

        // An end column of 0 excludes the trailing selected line.
        let mut excluding = doc("line1\nline2\nline3\nline4\nline5");
        excluding.set_selection(Position::new(1, 0), Position::new(3, 0));
        assert!(excluding.reverse_lines());
        assert_eq!(excluding.text(), "line1\nline3\nline2\nline4\nline5");

        // Empty documents are no-ops.
        let mut empty = doc("");
        assert!(!empty.reverse_lines());
        assert_eq!(empty.text(), "");
    }

    #[test]
    fn reverse_lines_is_one_undo_step() {
        let mut d = doc("a\nb\nc");
        let original = Selection::new(Position::new(0, 0));
        assert!(d.reverse_lines());
        assert_eq!(d.text(), "c\nb\na");
        assert!(d.undo());
        assert_eq!(d.text(), "a\nb\nc");
        assert_eq!(d.selection, original);
        assert!(d.redo());
        assert_eq!(d.text(), "c\nb\na");
    }

    #[test]
    fn trim_trailing_whitespace_matches_vscode() {
        let mut d = doc("hello   \nworld\t\t\n   \n\t \nkeep\nnot\u{00A0}");
        d.set_selection(Position::new(0, 8), Position::new(1, 6));
        assert!(d.trim_trailing_whitespace(&[], true));
        assert_eq!(d.text(), "hello\nworld\n\n\nkeep\nnot\u{00A0}");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 5), Position::new(1, 5))
        );

        let mut clean = doc("foo\nbar");
        assert!(!clean.trim_trailing_whitespace(&[], true));
        assert!(!clean.dirty);
        let mut empty = doc("");
        assert!(!empty.trim_trailing_whitespace(&[], true));
    }

    #[test]
    fn final_newline_participants_match_vscode() {
        let mut d = doc("abc");
        d.set_cursor(Position::new(0, 1), false);
        assert!(!d.trim_final_newlines());
        assert!(d.insert_final_newline());
        assert_eq!(d.text(), "abc\n");
        assert_eq!(d.cursor(), Position::new(0, 1));
        assert!(!d.insert_final_newline());

        let mut t = doc("abc\n\n\n");
        t.set_cursor(Position::new(3, 0), false);
        assert!(t.trim_final_newlines());
        assert_eq!(t.text(), "abc");
        assert_eq!(t.cursor(), Position::new(0, 3));
        assert!(!t.trim_final_newlines());
        assert!(t.insert_final_newline());
        assert_eq!(t.text(), "abc\n");
        // Undo restores the inserted newline, then the trimmed newlines.
        t.undo();
        assert_eq!(t.text(), "abc");
        t.undo();
        assert_eq!(t.text(), "abc\n\n\n");

        let mut spaced = doc("abc\n  \n");
        assert!(spaced.trim_final_newlines());
        assert_eq!(spaced.text(), "abc\n  ");
        assert!(spaced.insert_final_newline());
        assert_eq!(spaced.text(), "abc\n  \n");

        let mut empty = doc("");
        assert!(!empty.trim_final_newlines());
        assert!(!empty.insert_final_newline());
    }

    #[test]
    fn trim_trailing_whitespace_protects_cursors_and_strings() {
        // Protected cursors keep whitespace at or after the cursor, and a
        // cursor at line end skips the whole line.
        let mut p = doc("foo   \nbar   \nbaz   ");
        p.set_cursor(Position::new(2, 3), false);
        assert!(p.trim_trailing_whitespace(
            &[Position::new(0, 5), Position::new(1, 3)],
            true
        ));
        assert_eq!(p.text(), "foo  \nbar\nbaz");

        let mut end = doc("foo   \nbar   ");
        assert!(end.trim_trailing_whitespace(&[Position::new(0, 6)], true));
        assert_eq!(end.text(), "foo   \nbar");

        // With trimTrailingWhitespaceInRegexAndStrings disabled, trailing
        // whitespace inside multiline strings is preserved.
        let source = "s = \"\"\"hello   \n   \n\"\"\"\nx = 1   ";
        let mut strings = TextDocument::from_text(Some(PathBuf::from("a.py")), source);
        assert!(strings.trim_trailing_whitespace(&[], false));
        assert_eq!(
            strings.text(),
            "s = \"\"\"hello   \n   \n\"\"\"\nx = 1"
        );

        let mut all = TextDocument::from_text(Some(PathBuf::from("a.py")), source);
        assert!(all.trim_trailing_whitespace(&[], true));
        assert_eq!(all.text(), "s = \"\"\"hello\n\n\"\"\"\nx = 1");
    }

    #[test]
    fn transform_case_matches_vscode() {
        let mut d = doc("hello world");
        d.set_selection(Position::new(0, 0), Position::new(0, 11));
        assert!(d.transform_case(CaseTransform::Upper));
        assert_eq!(d.text(), "HELLO WORLD");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 11))
        );
        assert!(d.transform_case(CaseTransform::Lower));
        assert_eq!(d.text(), "hello world");

        // Collapsed cursor transforms the word at the cursor and keeps the
        // cursor column.
        d.set_cursor(Position::new(0, 2), false);
        assert!(d.transform_case(CaseTransform::Upper));
        assert_eq!(d.text(), "HELLO world");
        assert_eq!(d.selection, Selection::new(Position::new(0, 2)));
        d.set_cursor(Position::new(0, 3), false);
        assert!(d.transform_case(CaseTransform::Lower));
        assert_eq!(d.text(), "hello world");

        // Empty and whitespace-only lines have no word and are a no-op.
        let mut ws = doc("   ");
        ws.set_cursor(Position::new(0, 1), false);
        assert!(!ws.transform_case(CaseTransform::Upper));
        assert_eq!(ws.text(), "   ");
        assert_eq!(ws.selection, Selection::new(Position::new(0, 1)));

        // Title case matches VS Code's boundary regex.
        for (input, expected) in [
            ("hello world", "Hello World"),
            ("foO'baR'BaZ", "Foo'bar'baz"),
            ("foO[baR]BaZ", "Foo[Bar]Baz"),
            ("foO`baR~BaZ", "Foo`Bar~Baz"),
            ("foO^baR%BaZ", "Foo^Bar%Baz"),
            ("foO$baR!BaZ", "Foo$Bar!Baz"),
            ("'physician's assistant'", "'Physician's Assistant'"),
        ] {
            let mut t = doc(input);
            t.set_selection(Position::new(0, 0), Position::new(0, input.chars().count()));
            assert!(t.transform_case(CaseTransform::Title));
            assert_eq!(t.text(), expected, "title {input}");
        }

        // Snake case expands camel humps and updates the selection to cover
        // the transformed text.
        let mut snake = doc("parseHTMLString");
        snake.set_selection(Position::new(0, 0), Position::new(0, 15));
        assert!(snake.transform_case(CaseTransform::Snake));
        assert_eq!(snake.text(), "parse_html_string");
        assert_eq!(
            snake.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 17))
        );
        for (input, expected) in [
            ("getElementById", "get_element_by_id"),
            ("PascalCase", "pascal_case"),
            ("parseHTML4String", "parse_html4_string"),
            ("Capital_Snake_Case", "capital_snake_case"),
            ("iD", "i_d"),
            ("tEst", "t_est"),
        ] {
            let mut t = doc(input);
            t.set_selection(Position::new(0, 0), Position::new(0, input.chars().count()));
            assert!(t.transform_case(CaseTransform::Snake));
            assert_eq!(t.text(), expected, "snake {input}");
        }

        // Kebab case matches VS Code including underscore and mixed humps.
        for (input, expected) in [
            ("parseHTMLString", "parse-html-string"),
            ("getElementById", "get-element-by-id"),
            ("PascalCase", "pascal-case"),
            ("Capital_Snake_Case", "capital-snake-case"),
            ("parseHTML4String", "parse-html4-string"),
            ("_accessor: ServicesAccessor", "_accessor: services-accessor"),
            ("Kebab-Case", "kebab-case"),
        ] {
            let mut t = doc(input);
            t.set_selection(Position::new(0, 0), Position::new(0, input.chars().count()));
            assert!(t.transform_case(CaseTransform::Kebab));
            assert_eq!(t.text(), expected, "kebab {input}");
        }

        // Camel case.
        for (input, expected) in [
            ("camel from words", "camelFromWords"),
            ("from_snake_case", "fromSnakeCase"),
            ("from-kebab-case", "fromKebabCase"),
            ("alreadyCamel", "alreadyCamel"),
            ("ReTain_some_CAPitalization", "reTainSomeCAPitalization"),
            ("my_var.test_function()", "myVar.testFunction()"),
            ("öçş_öç_şğü_ğü", "öçşÖçŞğüĞü"),
            ("XMLHttpRequest", "XMLHttpRequest"),
        ] {
            let mut t = doc(input);
            t.set_selection(Position::new(0, 0), Position::new(0, input.chars().count()));
            let changed = t.transform_case(CaseTransform::Camel);
            assert_eq!(changed, input != expected, "camel changed {input}");
            assert_eq!(t.text(), expected, "camel {input}");
        }
        let mut multiline = doc("\tfunction hello_world() {\n\t\treturn some_global_object;\n\t}");
        multiline.set_selection(Position::new(0, 0), Position::new(2, 1));
        assert!(multiline.transform_case(CaseTransform::Camel));
        assert_eq!(
            multiline.text(),
            "\tfunction helloWorld() {\n\t\treturn someGlobalObject;\n\t}"
        );

        // Pascal case preserves capitalization inside words and splits at dots.
        for (input, expected) in [
            ("hello world", "HelloWorld"),
            ("parseHTMLString", "ParseHTMLString"),
            ("getElementById", "GetElementById"),
            ("PascalCase", "PascalCase"),
            ("audioConverter.convertM4AToMP3();", "AudioConverter.ConvertM4AToMP3();"),
            ("Capital_Snake_Case", "CapitalSnakeCase"),
            ("parseHTML4String", "ParseHTML4String"),
            ("Kebab-Case", "KebabCase"),
            ("FOO_BAR", "FooBar"),
            ("FOO BAR A", "FooBarA"),
            ("xML_HTTP-reQUEsT", "XmlHttpReQUEsT"),
            ("ÉCOLE", "École"),
            ("ΩMEGA_CASE", "ΩmegaCase"),
            ("ДОМ_ТЕСТ", "ДомТест"),
        ] {
            let mut t = doc(input);
            t.set_selection(Position::new(0, 0), Position::new(0, input.chars().count()));
            let changed = t.transform_case(CaseTransform::Pascal);
            assert_eq!(changed, input != expected, "pascal changed {input}");
            assert_eq!(t.text(), expected, "pascal {input}");
        }

        // A collapsed cursor at the end of a camel word stays at the end of
        // the transformed word.
        let mut end = doc("parseHTMLString");
        end.set_cursor(Position::new(0, 15), false);
        assert!(end.transform_case(CaseTransform::Snake));
        assert_eq!(end.text(), "parse_html_string");
        assert_eq!(end.selection, Selection::new(Position::new(0, 17)));

        // Transform is a single undo step.
        let mut undo = doc("hello_world");
        undo.set_selection(Position::new(0, 0), Position::new(0, 11));
        assert!(undo.transform_case(CaseTransform::Camel));
        assert_eq!(undo.text(), "helloWorld");
        assert!(undo.undo());
        assert_eq!(undo.text(), "hello_world");
        assert_eq!(
            undo.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 11))
        );
    }

    #[test]
    fn shift_lines_matches_vscode_basic_selection() {
        let lines = [
            "My First Line",
            "\t\tMy Second Line",
            "    Third Line",
            "",
            "123",
        ];
        // Bug 9503: shifting without any selection.
        assert_shift_cmd(
            &lines,
            vscode_selection(1, 1, 1, 1),
            false,
            true,
            &[
                "\tMy First Line",
                "\t\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(1, 2, 1, 2),
        );
        // Single-line reversed selection.
        assert_shift_cmd(
            &lines,
            vscode_selection(1, 3, 1, 1),
            false,
            true,
            &[
                "\tMy First Line",
                "\t\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(1, 4, 1, 1),
        );
        // Simple shift over the first two lines.
        assert_shift_cmd(
            &lines,
            vscode_selection(1, 1, 2, 1),
            false,
            true,
            &[
                "\tMy First Line",
                "\t\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(1, 1, 2, 1),
        );
        // Shifting on two separate lines.
        assert_shift_cmd(
            &[
                "\tMy First Line",
                "\t\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(2, 1, 3, 1),
            false,
            true,
            &[
                "\tMy First Line",
                "\t\t\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(2, 1, 3, 1),
        );
        // Selection starting mid-line on two lines.
        assert_shift_cmd(
            &lines,
            vscode_selection(1, 2, 2, 2),
            false,
            true,
            &[
                "\tMy First Line",
                "\t\t\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(1, 3, 2, 2),
        );
        // Reversed two-line selection shifted again.
        assert_shift_cmd(
            &lines,
            vscode_selection(2, 2, 1, 2),
            false,
            true,
            &[
                "\tMy First Line",
                "\t\t\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(2, 2, 1, 3),
        );
        // Shifting at end of file.
        assert_shift_cmd(
            &lines,
            vscode_selection(4, 1, 5, 2),
            false,
            true,
            &[
                "My First Line",
                "\t\tMy Second Line",
                "    Third Line",
                "",
                "\t123",
            ],
            vscode_selection(4, 1, 5, 3),
        );
        // Issue #1120: TAB should not indent empty lines in a multi-line
        // selection, but a single empty line is indented.
        assert_shift_cmd(
            &lines,
            vscode_selection(1, 1, 5, 2),
            false,
            true,
            &[
                "\tMy First Line",
                "\t\t\tMy Second Line",
                "\t\tThird Line",
                "",
                "\t123",
            ],
            vscode_selection(1, 1, 5, 3),
        );
        assert_shift_cmd(
            &lines,
            vscode_selection(4, 1, 5, 1),
            false,
            true,
            &[
                "My First Line",
                "\t\tMy Second Line",
                "    Third Line",
                "\t",
                "123",
            ],
            vscode_selection(4, 1, 5, 1),
        );
    }

    #[test]
    fn unshift_lines_matches_vscode() {
        let lines = [
            "My First Line",
            "\t\tMy Second Line",
            "    Third Line",
            "",
            "123",
        ];
        // Named "unshift" upstream but performs a shift.
        assert_shift_cmd(
            &lines,
            vscode_selection(2, 3, 2, 1),
            false,
            true,
            &[
                "My First Line",
                "\t\t\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(2, 3, 2, 1),
        );
        assert_shift_cmd(
            &lines,
            vscode_selection(2, 1, 2, 3),
            false,
            true,
            &[
                "My First Line",
                "\t\t\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(2, 1, 2, 3),
        );
        // Simple unshift with no edits on unindented lines.
        assert_shift_cmd(
            &lines,
            vscode_selection(1, 1, 2, 1),
            true,
            true,
            &lines,
            vscode_selection(1, 1, 2, 1),
        );
        // Unshifting on two lines.
        assert_shift_cmd(
            &lines,
            vscode_selection(1, 2, 2, 2),
            true,
            true,
            &[
                "My First Line",
                "\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(1, 2, 2, 2),
        );
        assert_shift_cmd(
            &lines,
            vscode_selection(2, 3, 2, 1),
            true,
            true,
            &[
                "My First Line",
                "\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(2, 2, 2, 1),
        );
        // Unshifting at the end of the file.
        assert_shift_cmd(
            &lines,
            vscode_selection(4, 1, 5, 2),
            true,
            true,
            &lines,
            vscode_selection(4, 1, 5, 2),
        );
        // Repeated unshift then shift.
        assert_shift_cmd(
            &lines,
            vscode_selection(1, 1, 5, 4),
            true,
            true,
            &[
                "My First Line",
                "\tMy Second Line",
                "Third Line",
                "",
                "123",
            ],
            vscode_selection(1, 1, 5, 4),
        );
        assert_shift_cmd(
            &[
                "My First Line",
                "\tMy Second Line",
                "Third Line",
                "",
                "123",
            ],
            vscode_selection(1, 1, 5, 4),
            true,
            true,
            &[
                "My First Line",
                "My Second Line",
                "Third Line",
                "",
                "123",
            ],
            vscode_selection(1, 1, 5, 4),
        );
        assert_shift_cmd(
            &[
                "My First Line",
                "My Second Line",
                "Third Line",
                "",
                "123",
            ],
            vscode_selection(1, 1, 5, 4),
            false,
            true,
            &[
                "\tMy First Line",
                "\tMy Second Line",
                "\tThird Line",
                "",
                "\t123",
            ],
            vscode_selection(1, 1, 5, 5),
        );
        // Bug 9119: unshift from first column.
        assert_shift_cmd(
            &lines,
            vscode_selection(2, 1, 2, 1),
            true,
            true,
            &[
                "My First Line",
                "\tMy Second Line",
                "    Third Line",
                "",
                "123",
            ],
            vscode_selection(2, 1, 2, 1),
        );
    }

    #[test]
    fn shift_lines_doc_block_comments_match_vscode() {
        let id = "bucode-doc-cfg-block-shift-test";
        let doc_lines = [
            "",
            "/**",
            " * a doc comment",
            " */",
            "function hello() {}",
        ];
        // Issue #348: indenting around doc block comments.
        assert_shift_doc(
            doc_block_comment_doc(id, &doc_lines),
            vscode_selection(1, 1, 5, 20),
            false,
            4,
            4,
            false,
            true,
            &[
                "",
                "\t/**",
                "\t * a doc comment",
                "\t */",
                "\tfunction hello() {}",
            ],
            vscode_selection(1, 1, 5, 21),
        );
        assert_shift_doc(
            doc_block_comment_doc(id, &doc_lines),
            vscode_selection(1, 1, 5, 20),
            true,
            4,
            4,
            false,
            true,
            &doc_lines,
            vscode_selection(1, 1, 5, 20),
        );
        assert_shift_doc(
            doc_block_comment_doc(
                id,
                &[
                    "\t",
                    "\t/**",
                    "\t * a doc comment",
                    "\t */",
                    "\tfunction hello() {}",
                ],
            ),
            vscode_selection(1, 1, 5, 21),
            true,
            4,
            4,
            false,
            true,
            &doc_lines,
            vscode_selection(1, 1, 5, 20),
        );
        // Issue #1609: wrong indentation of block comments.
        assert_shift_doc(
            doc_block_comment_doc(
                id,
                &[
                    "",
                    "/**",
                    " * test",
                    " *",
                    " * @type {number}",
                    " */",
                    "var foo = 0;",
                ],
            ),
            vscode_selection(1, 1, 7, 13),
            false,
            4,
            4,
            false,
            true,
            &[
                "",
                "\t/**",
                "\t * test",
                "\t *",
                "\t * @type {number}",
                "\t */",
                "\tvar foo = 0;",
            ],
            vscode_selection(1, 1, 7, 14),
        );
        crate::model::syntax::set_runtime_language_configuration(id, None);
    }

    #[test]
    fn shift_lines_leading_whitespace_without_tab_stops_matches_vscode() {
        let indented = [
            "   Written | Numeric",
            "       one | 1",
            "       two | 2",
            "     three | 3",
            "      four | 4",
            "      five | 5",
            "       six | 6",
            "     seven | 7",
            "     eight | 8",
            "      nine | 9",
            "       ten | 10",
            "    eleven | 11",
            "",
        ];
        let indented_more = [
            "       Written | Numeric",
            "           one | 1",
            "           two | 2",
            "         three | 3",
            "          four | 4",
            "          five | 5",
            "           six | 6",
            "         seven | 7",
            "         eight | 8",
            "          nine | 9",
            "           ten | 10",
            "        eleven | 11",
            "",
        ];
        let selection = vscode_selection(1, 1, 13, 1);
        // Issue #1620 a): indent with spaces, no tab stops.
        assert_shift_doc(
            doc(&indented.join("\n")),
            selection,
            false,
            4,
            4,
            true,
            false,
            &indented_more,
            selection,
        );
        // Issue #1620 b): outdent with spaces, no tab stops.
        assert_shift_doc(
            doc(&indented_more.join("\n")),
            selection,
            true,
            4,
            4,
            true,
            false,
            &indented,
            selection,
        );
        // Issue #1620 c): outdent with tabs, no tab stops.
        assert_shift_doc(
            doc(&indented_more.join("\n")),
            selection,
            true,
            4,
            4,
            false,
            false,
            &indented,
            selection,
        );
        // Issue #1620 d): lines led by a tab outdent by one tab.
        let tabbed = [
            "\t   Written | Numeric",
            "\t       one | 1",
            "\t       two | 2",
            "\t     three | 3",
            "\t      four | 4",
            "\t      five | 5",
            "\t       six | 6",
            "\t     seven | 7",
            "\t     eight | 8",
            "\t      nine | 9",
            "\t       ten | 10",
            "\t    eleven | 11",
            "",
        ];
        assert_shift_doc(
            doc(&tabbed.join("\n")),
            selection,
            true,
            4,
            4,
            true,
            false,
            &indented,
            selection,
        );
    }

    #[test]
    fn shift_lines_monaco_443_and_tab_stop_matrix_match_vscode() {
        // Issue microsoft/monaco-editor#443: indenting a single row must not
        // delete selected text.
        assert_shift_doc(
            doc("Hello world!\nanother line"),
            vscode_selection(1, 1, 1, 13),
            false,
            4,
            4,
            false,
            true,
            &["\tHello world!", "another line"],
            vscode_selection(1, 1, 1, 14),
        );

        // Bug #16815: Shift+Tab goes back to the tab stop. Each case replaces
        // the leading indentation with the expected indent count.
        let run = |is_unshift: bool,
                   tab_size: usize,
                   indent_size: usize,
                   insert_spaces: bool,
                   line_text: &str,
                   expected_indents: usize| {
            let mut d = doc(&format!("{line_text}aaa"));
            d.set_selection(
                Position::new(0, 0),
                Position::new(0, line_text.chars().count() + 3),
            );
            let changed = d.shift_lines(is_unshift, tab_size, indent_size, insert_spaces, true);
            let one_indent = if insert_spaces {
                " ".repeat(indent_size)
            } else {
                "\t".to_string()
            };
            let expected = format!("{}aaa", one_indent.repeat(expected_indents));
            assert_eq!(
                changed,
                line_text != one_indent.repeat(expected_indents),
                "changed unshift={is_unshift} spaces={insert_spaces} input={line_text:?}"
            );
            assert_eq!(
                d.line_owned(0),
                expected,
                "unshift={is_unshift} spaces={insert_spaces} tab={tab_size} indent={indent_size} input={line_text:?}"
            );
        };
        let test_indentation = |line_text: &str, expected_outdent: usize, expected_indent: usize| {
            run(true, 4, 4, true, line_text, expected_outdent);
            run(true, 4, 4, false, line_text, expected_outdent);
            run(false, 4, 4, true, line_text, expected_indent);
            run(false, 4, 4, false, line_text, expected_indent);
        };

        // insertSpaces: true / false
        // 0 => 0
        test_indentation("", 0, 1);

        // 1 => 0
        test_indentation("\t", 0, 2);
        test_indentation(" ", 0, 1);
        test_indentation(" \t", 0, 2);
        test_indentation("  ", 0, 1);
        test_indentation("  \t", 0, 2);
        test_indentation("   ", 0, 1);
        test_indentation("   \t", 0, 2);
        test_indentation("    ", 0, 2);

        // 2 => 1
        test_indentation("\t\t", 1, 3);
        test_indentation("\t ", 1, 2);
        test_indentation("\t \t", 1, 3);
        test_indentation("\t  ", 1, 2);
        test_indentation("\t  \t", 1, 3);
        test_indentation("\t   ", 1, 2);
        test_indentation("\t   \t", 1, 3);
        test_indentation("\t    ", 1, 3);
        test_indentation(" \t\t", 1, 3);
        test_indentation(" \t ", 1, 2);
        test_indentation(" \t \t", 1, 3);
        test_indentation(" \t  ", 1, 2);
        test_indentation(" \t  \t", 1, 3);
        test_indentation(" \t   ", 1, 2);
        test_indentation(" \t   \t", 1, 3);
        test_indentation(" \t    ", 1, 3);
        test_indentation("  \t\t", 1, 3);
        test_indentation("  \t ", 1, 2);
        test_indentation("  \t \t", 1, 3);
        test_indentation("  \t  ", 1, 2);
        test_indentation("  \t  \t", 1, 3);
        test_indentation("  \t   ", 1, 2);
        test_indentation("  \t   \t", 1, 3);
        test_indentation("  \t    ", 1, 3);
        test_indentation("   \t\t", 1, 3);
        test_indentation("   \t ", 1, 2);
        test_indentation("   \t \t", 1, 3);
        test_indentation("   \t  ", 1, 2);
        test_indentation("   \t  \t", 1, 3);
        test_indentation("   \t   ", 1, 2);
        test_indentation("   \t   \t", 1, 3);
        test_indentation("   \t    ", 1, 3);
        test_indentation("    \t", 1, 3);
        test_indentation("     ", 1, 2);
        test_indentation("     \t", 1, 3);
        test_indentation("      ", 1, 2);
        test_indentation("      \t", 1, 3);
        test_indentation("       ", 1, 2);
        test_indentation("       \t", 1, 3);
        test_indentation("        ", 1, 3);

        // 3 => 2
        test_indentation("         ", 2, 3);
    }

    #[test]
    fn indent_lines_public_actions_and_undo() {
        // Bug 18276: cursor position after indenting is preserved.
        let mut d = doc("function baz() {");
        d.set_cursor(Position::new(0, 1), false);
        assert!(d.shift_lines(false, 4, 4, false, true));
        assert_eq!(d.text(), "\tfunction baz() {");
        assert_eq!(d.selection, Selection::new(Position::new(0, 2)));

        // Issue #80736: cursor at the start of a line does not select the
        // inserted indentation.
        let mut d = doc("Some text");
        d.set_cursor(Position::new(0, 0), false);
        assert!(d.shift_lines(false, 4, 4, false, true));
        assert_eq!(d.text(), "\tSome text");
        assert_eq!(d.selection, Selection::new(Position::new(0, 1)));

        // Indenting an empty line moves the cursor after the indentation when
        // tab stops are disabled.
        let mut d = doc("");
        d.set_cursor(Position::new(0, 0), false);
        assert!(d.shift_lines(false, 4, 4, true, false));
        assert_eq!(d.text(), "    ");
        assert_eq!(d.selection, Selection::new(Position::new(0, 4)));

        // Public actions use four-space indentation, respect reversed
        // selections, and are single undo steps.
        let mut d = doc("alpha\nbeta\ngamma");
        d.set_selection(Position::new(2, 2), Position::new(0, 1));
        assert!(d.indent_lines());
        assert_eq!(d.text(), "    alpha\n    beta\n    gamma");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(2, 6), Position::new(0, 5))
        );
        assert!(d.undo());
        assert_eq!(d.text(), "alpha\nbeta\ngamma");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(2, 2), Position::new(0, 1))
        );
        assert!(d.redo());
        assert!(d.outdent_lines());
        assert_eq!(d.text(), "alpha\nbeta\ngamma");

        // A selection starting at column zero keeps its normalized start
        // column put while the end tracks the inserted indentation.
        d.set_selection(Position::new(0, 0), Position::new(1, 3));
        assert!(d.indent_lines());
        assert_eq!(d.text(), "    alpha\n    beta\ngamma");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(1, 7))
        );
        assert!(d.outdent_lines());
        assert_eq!(d.text(), "alpha\nbeta\ngamma");

        // Outdenting unindented text is a no-op.
        assert!(!d.outdent_lines());
    }

    #[test]
    fn trim_trailing_whitespace_is_one_undo_step() {
        let mut d = doc("foo   \nbar\t");
        let original = Selection::new(Position::new(0, 2));
        d.set_cursor(original.cursor, false);
        assert!(d.trim_trailing_whitespace(&[], true));
        assert_eq!(d.text(), "foo\nbar");
        assert_eq!(d.selection, original);
        assert!(d.undo());
        assert_eq!(d.text(), "foo   \nbar\t");
        assert!(d.redo());
        assert_eq!(d.text(), "foo\nbar");
    }

    #[test]
    fn toggle_block_comment_wraps_and_unwraps_selections() {
        let mut d = TextDocument::from_text(Some(PathBuf::from("a.rs")), "let a = 1;");
        d.set_selection(Position::new(0, 4), Position::new(0, 5));
        assert!(d.toggle_block_comment());
        assert_eq!(d.text(), "let /* a */ = 1;");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 7), Position::new(0, 8))
        );
        assert!(d.toggle_block_comment());
        assert_eq!(d.text(), "let a = 1;");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 4), Position::new(0, 5))
        );

        // Multi-line selections wrap and restore exactly.
        let mut m = TextDocument::from_text(Some(PathBuf::from("a.rs")), "foo\nbar");
        m.set_selection(Position::new(0, 1), Position::new(1, 2));
        assert!(m.toggle_block_comment());
        assert_eq!(m.text(), "f/* oo\nba */r");
        assert_eq!(
            m.selection,
            Selection::between(Position::new(0, 4), Position::new(1, 2))
        );
        assert!(m.toggle_block_comment());
        assert_eq!(m.text(), "foo\nbar");
        assert_eq!(
            m.selection,
            Selection::between(Position::new(0, 1), Position::new(1, 2))
        );

        // Empty selection inserts an empty comment pair with the cursor
        // between the padding spaces; toggling again removes the pair.
        let mut c = TextDocument::from_text(Some(PathBuf::from("a.rs")), "abc");
        c.set_cursor(Position::new(0, 1), false);
        assert!(c.toggle_block_comment());
        assert_eq!(c.text(), "a/*  */bc");
        assert_eq!(c.cursor(), Position::new(0, 4));
        assert!(c.toggle_block_comment());
        assert_eq!(c.text(), "abc");
        assert_eq!(c.cursor(), Position::new(0, 1));

        // Plain text has no block comment delimiters.
        let mut t = doc("hello");
        t.set_selection(Position::new(0, 0), Position::new(0, 5));
        assert!(!t.toggle_block_comment());
        assert_eq!(t.text(), "hello");
    }

    #[test]
    fn toggle_block_comment_is_atomic_for_undo_redo() {
        let mut d = TextDocument::from_text(Some(PathBuf::from("a.rs")), "foo bar");
        d.set_selection(Position::new(0, 0), Position::new(0, 3));
        assert!(d.toggle_block_comment());
        assert_eq!(d.text(), "/* foo */ bar");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 3), Position::new(0, 6))
        );
        assert!(d.undo());
        assert_eq!(d.text(), "foo bar");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 3))
        );
        assert!(d.can_redo());
        assert!(d.redo());
        assert_eq!(d.text(), "/* foo */ bar");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 3), Position::new(0, 6))
        );
    }

    #[test]
    fn toggle_block_comment_handles_spaces_unicode_and_language_defaults() {
        let mut spaced = TextDocument::from_text(Some(PathBuf::from("a.rs")), "/* x */");
        spaced.set_selection(Position::new(0, 3), Position::new(0, 4));
        assert!(spaced.toggle_block_comment());
        assert_eq!(spaced.text(), "x");
        assert_eq!(
            spaced.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 1))
        );

        let mut tight = TextDocument::from_text(Some(PathBuf::from("a.rs")), "/*x*/");
        tight.set_selection(Position::new(0, 2), Position::new(0, 3));
        assert!(tight.toggle_block_comment());
        assert_eq!(tight.text(), "x");

        let mut empty = TextDocument::from_text(Some(PathBuf::from("a.rs")), "/*  */");
        empty.set_cursor(Position::new(0, 3), false);
        assert!(empty.toggle_block_comment());
        assert_eq!(empty.text(), "");
        assert_eq!(empty.cursor(), Position::new(0, 0));

        let mut unicode = TextDocument::from_text(Some(PathBuf::from("a.rs")), "é let x;");
        unicode.set_selection(Position::new(0, 6), Position::new(0, 7));
        assert!(unicode.toggle_block_comment());
        assert_eq!(unicode.text(), "é let /* x */;");
        assert_eq!(
            unicode.selection,
            Selection::between(Position::new(0, 9), Position::new(0, 10))
        );
        assert!(unicode.toggle_block_comment());
        assert_eq!(unicode.text(), "é let x;");
        assert_eq!(
            unicode.selection,
            Selection::between(Position::new(0, 6), Position::new(0, 7))
        );

        let mut html = TextDocument::from_text(Some(PathBuf::from("a.html")), "<p>");
        html.set_selection(Position::new(0, 0), Position::new(0, 3));
        assert!(html.toggle_block_comment());
        assert_eq!(html.text(), "<!-- <p> -->");
        assert!(html.toggle_block_comment());
        assert_eq!(html.text(), "<p>");

        let mut py = TextDocument::from_text(Some(PathBuf::from("a.py")), "x = 1");
        py.set_selection(Position::new(0, 0), Position::new(0, 1));
        assert!(py.toggle_block_comment());
        assert_eq!(py.text(), "\"\"\" x \"\"\" = 1");
        // Removing symmetric triple-quote delimiters requires the selection
        // to bracket the comment tokens, matching VS Code's token lookup.
        py.set_selection(Position::new(0, 0), Position::new(0, 9));
        assert!(py.toggle_block_comment());
        assert_eq!(py.text(), "x = 1");
        assert_eq!(
            py.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 1))
        );

        let id = "bucode-doc-cfg-block-comment-test";
        let mut custom = configured_doc(
            id,
            serde_json::json!({ "comments": { "blockComment": ["<#", "#>"] } }),
            "abc",
        );
        custom.set_selection(Position::new(0, 0), Position::new(0, 3));
        assert!(custom.toggle_block_comment());
        assert_eq!(custom.text(), "<# abc #>");
        assert!(custom.toggle_block_comment());
        assert_eq!(custom.text(), "abc");
        crate::model::syntax::set_runtime_language_configuration(id, None);
    }

    #[test]
    fn saving_clears_dirty_and_undo_restores_dirty() {
        let dir = std::env::temp_dir().join(format!("bucode-doc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        std::fs::write(&path, "one").unwrap();
        let mut d = TextDocument::open(&path).unwrap();
        assert!(!d.dirty);
        let end = Position::new(0, d.line_len(0));
        d.set_cursor(end, false);
        d.insert_text("!");
        assert!(d.dirty);
        d.save().unwrap();
        assert!(!d.dirty);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one!");
        d.undo();
        assert_eq!(d.text(), "one");
        assert!(d.dirty);
        // Undo back onto the saved revision after a save clears dirty; redo
        // makes it dirty again.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dirty_tracks_save_point_across_undo_and_redo() {
        let mut d = doc("abc");
        d.set_cursor(Position::new(0, 3), false);
        d.insert_text("d");
        d.save_as(std::env::temp_dir().join(format!(
            "bucode-dirty-{}.txt",
            std::process::id()
        )))
        .unwrap();
        assert!(!d.dirty);
        d.type_char('e');
        assert!(d.dirty);
        d.undo();
        assert!(!d.dirty, "undo back to the saved state clears dirty");
        d.redo();
        assert!(d.dirty, "redo away from the saved state is dirty");
        let _ = std::fs::remove_file(d.path.clone().unwrap());
    }

    #[test]
    fn position_offset_round_trip() {
        let d = doc("abc\ndéf\n\nxyz");
        for line in 0..d.line_count() {
            for col in 0..=d.line_len(line) {
                let pos = Position::new(line, col);
                let off = d.offset_of(pos);
                assert_eq!(d.position_of_offset(off), pos, "{pos:?}");
            }
        }
    }

    #[test]
    fn edits_record_document_changes() {
        let mut d = doc("hello world");
        let _ = d.take_changes();
        d.set_selection(Position::new(0, 6), Position::new(0, 11));
        d.insert_text("there");
        let changes = d.take_changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].start, Position::new(0, 6));
        assert_eq!(changes[0].end, Position::new(0, 11));
        assert_eq!(changes[0].start_utf16, 6);
        assert_eq!(changes[0].end_utf16, 11);
        assert_eq!(changes[0].removed, "world");
        assert_eq!(changes[0].inserted, "there");
        assert!(d.take_changes().is_empty());
        d.undo();
        let undo_changes = d.take_changes();
        assert_eq!(undo_changes.len(), 1);
        assert_eq!(undo_changes[0].removed, "there");
        assert_eq!(undo_changes[0].inserted, "world");
    }

    #[test]
    fn large_file_edits_are_rope_based() {
        // ~2.2 MB, 50k lines.
        let mut text = String::with_capacity(2_400_000);
        for i in 0..50_000 {
            text.push_str(&format!("fn line_{i:05}() -> u32 {{ {i} }}\n"));
        }
        let mut d = TextDocument::from_text(Some(PathBuf::from("big.rs")), &text);
        assert_eq!(d.line_count(), 50_001);
        assert!(d.chunk_count() < 500, "chunks: {}", d.chunk_count());
        // Editing the middle touches the rope without rewriting the text.
        let mid = 25_000;
        let line = d.line_owned(mid);
        let col = line.len();
        d.set_cursor(Position::new(mid, col), false);
        d.insert_text(" // edited");
        assert_eq!(d.line_len(mid), col + 10);
        assert_eq!(d.text().lines().nth(mid).unwrap().len(), col + 10);
        assert_eq!(d.line_count(), 50_001);
        // Find scans through the rope and honours the limit.
        let hits = d.find_all("line_49999", true, 10);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].start.line, 49_999);
        // Undo/redo remain O(edit).
        assert!(d.undo());
        assert_eq!(d.line_len(mid), col);
        assert!(d.redo());
        assert_eq!(d.line_len(mid), col + 10);
    }

    #[test]
    fn syntax_is_skipped_for_huge_documents() {
        let big = "a\n".repeat(160_000);
        let d = TextDocument::from_text(Some(PathBuf::from("big.rs")), &big);
        assert!(!d.syntax_enabled());
    }

    #[test]
    fn utf16_conversions_handle_astral_characters() {
        // "a😀b": char cols 0..4, UTF-16 units 0,1,3,4.
        let line = "a😀b";
        assert_eq!(utf16_col(line, 0), 0);
        assert_eq!(utf16_col(line, 1), 1);
        assert_eq!(utf16_col(line, 2), 3);
        assert_eq!(utf16_col(line, 3), 4);
        assert_eq!(char_col_from_utf16(line, 0), 0);
        assert_eq!(char_col_from_utf16(line, 1), 1);
        assert_eq!(char_col_from_utf16(line, 3), 2);
        assert_eq!(char_col_from_utf16(line, 4), 3);
        let mut d = doc("a😀b");
        d.set_cursor(Position::new(0, 2), false);
        d.insert_text("X");
        let ch = d.take_changes();
        assert_eq!(ch[0].start_utf16, 3);
        assert_eq!(ch[0].end_utf16, 3);
        assert!(d.text() == "a😀Xb");
    }

    #[test]
    fn local_selection_ranges_follow_vscode_smart_select() {
        // camelCase subword -> word -> line -> full document.
        let d = doc("fooBar baz\nsecond");
        assert_eq!(
            d.local_selection_ranges(Position::new(0, 4)),
            vec![
                (Position::new(0, 3), Position::new(0, 6)),
                (Position::new(0, 0), Position::new(0, 6)),
                (Position::new(0, 0), Position::new(0, 10)),
                (Position::new(0, 0), Position::new(1, 6)),
            ]
        );

        // Bracket pairs wrap the word on a single line.
        let d = doc("let x = foo(bar);");
        assert_eq!(
            d.local_selection_ranges(Position::new(0, 14)),
            vec![
                (Position::new(0, 12), Position::new(0, 15)),
                (Position::new(0, 11), Position::new(0, 16)),
                (Position::new(0, 0), Position::new(0, 17)),
            ]
        );

        // A whitespace-only line is selectable as a range of its own.
        let d = doc("a\n    \nb");
        assert_eq!(
            d.local_selection_ranges(Position::new(1, 2)),
            vec![
                (Position::new(1, 0), Position::new(1, 4)),
                (Position::new(0, 0), Position::new(2, 1)),
            ]
        );
    }

    #[test]
    fn matching_bracket_finds_pairs_across_lines_and_skips_mismatches() {
        let mut d = doc("fn main() {\n    let x = (1 + (2 * 3));\n    [a, b]\n}");
        d.set_cursor(Position::new(0, 10), false); // on '{'
        assert_eq!(
            d.matching_bracket(),
            Some((Position::new(0, 10), Position::new(3, 0)))
        );
        // On the closing brace at the end (after it).
        d.set_cursor(Position::new(3, 1), false);
        assert_eq!(
            d.matching_bracket(),
            Some((Position::new(0, 10), Position::new(3, 0)))
        );
        // Nested parentheses on line 1.
        d.set_cursor(Position::new(1, 12), false); // first '('
        assert_eq!(
            d.matching_bracket(),
            Some((Position::new(1, 12), Position::new(1, 24)))
        );
        let line = d.line_owned(1);
        let inner = line.find("(2").unwrap();
        d.set_cursor(Position::new(1, inner), false);
        assert_eq!(
            d.matching_bracket(),
            Some((Position::new(1, inner), Position::new(1, inner + 6)))
        );
        // Square brackets on line 2.
        d.set_cursor(Position::new(2, 4), false);
        assert_eq!(
            d.matching_bracket(),
            Some((Position::new(2, 4), Position::new(2, 9)))
        );
        // Not on a bracket.
        d.set_cursor(Position::new(0, 0), false);
        assert_eq!(d.matching_bracket(), None);
        // Unbalanced.
        let mut u = doc("(abc");
        u.set_cursor(Position::new(0, 0), false);
        assert_eq!(u.matching_bracket(), None);
    }

    #[test]
    fn jump_and_select_to_bracket_match_vscode() {
        let mut d = doc("fn main() {\n    let x = (1 + 2);\n}");
        d.set_cursor(Position::new(0, 10), false); // on '{'
        assert!(d.jump_to_bracket());
        assert_eq!(d.cursor(), Position::new(2, 0));
        assert!(d.jump_to_bracket());
        assert_eq!(d.cursor(), Position::new(0, 10));

        // Cursor right after an opening bracket jumps to its matching close.
        d.set_cursor(Position::new(1, 13), false);
        assert!(d.jump_to_bracket());
        assert_eq!(d.cursor(), Position::new(1, 18));

        // Select to Bracket includes both matching brackets.
        d.set_cursor(Position::new(1, 12), false);
        assert!(d.select_to_bracket());
        assert_eq!(d.selected_text(), "(1 + 2)");
        assert_eq!(d.selection.anchor, Position::new(1, 12));
        assert_eq!(d.selection.cursor, Position::new(1, 19));

        // Outside brackets is a no-op and does not move the cursor.
        d.set_cursor(Position::new(0, 0), false);
        assert!(!d.jump_to_bracket());
        assert!(!d.select_to_bracket());
        assert_eq!(d.cursor(), Position::new(0, 0));
    }

    #[test]
    fn apply_edit_is_undoable_and_moves_cursor() {
        let mut d = doc("let x = 1;");
        d.apply_edit(Position::new(0, 8), Position::new(0, 9), "42");
        assert_eq!(d.text(), "let x = 42;");
        assert_eq!(d.cursor(), Position::new(0, 10));
        d.undo();
        assert_eq!(d.text(), "let x = 1;");
    }

    #[test]
    fn out_of_range_edits_clamp_to_ordered_ranges() {
        let mut d = doc("abcdef");
        assert_eq!(d.slice(Position::new(0, 5), Position::new(1, 0)), "abcde");
        let _ = d.take_changes();
        d.apply_edit(Position::new(0, 5), Position::new(1, 0), "X");
        let changes = d.take_changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].start, Position::new(0, 0));
        assert_eq!(changes[0].end, Position::new(0, 5));
        assert_eq!(changes[0].removed, "abcde");
        assert_eq!(d.text(), "Xf");
        assert!(d.undo());
        assert_eq!(d.text(), "abcdef");

        let mut e = doc("abc");
        e.apply_edit(Position::new(0, 1), Position::new(9, 99), "Z");
        let changes = e.take_changes();
        assert_eq!(changes[0].start, Position::new(0, 1));
        assert_eq!(changes[0].end, Position::new(0, 3));
        assert_eq!(e.text(), "aZ");
    }

    #[test]
    fn save_writes_atomically_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!("bucode-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file.rs");
        std::fs::write(&path, "old").unwrap();
        let mut d = TextDocument::open(&path).unwrap();
        d.select_all();
        d.insert_text("new contents");
        d.save().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new contents");
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["file.rs".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_refuses_preexisting_temp_symlink_and_preserves_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = std::env::temp_dir().join(format!(
            "bucode-atomic-symlink-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file.rs");
        let victim = dir.join("victim.txt");
        std::fs::write(&path, "old").unwrap();
        std::fs::write(&victim, "untouched").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let mut d = TextDocument::open(&path).unwrap();
        d.select_all();
        d.insert_text("new");
        let old_temp = dir.join(format!(
            ".file.rs.bucode-tmp-{}-{}",
            std::process::id(),
            d.version
        ));
        symlink(&victim, &old_temp).unwrap();

        d.save().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        assert!(std::fs::symlink_metadata(&old_temp)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    fn configured_doc(
        language_id: &str,
        configuration: serde_json::Value,
        text: &str,
    ) -> TextDocument {
        let spec = crate::model::syntax::LanguageSpec {
            id: language_id.to_string(),
            ..Default::default()
        };
        crate::model::syntax::register_extension_languages(&[spec], &[]);
        crate::model::syntax::set_runtime_language_configuration(
            language_id,
            Some(configuration),
        );
        let mut doc = TextDocument::from_text(None, text);
        doc.set_language(Language::from_id(language_id));
        doc
    }

    #[test]
    fn configured_line_comment_and_auto_closing_pairs_work() {
        let id = "bucode-doc-cfg-pairs-test";
        let mut d = configured_doc(
            id,
            serde_json::json!({
                "comments": { "lineComment": ";;" },
                "autoClosingPairs": [
                    { "open": "<", "close": ">" },
                    { "open": "\"", "close": "\"" }
                ]
            }),
            "foo",
        );
        d.set_cursor(Position::new(0, 3), false);
        assert!(d.toggle_line_comment());
        assert_eq!(d.text(), ";; foo");
        assert!(d.toggle_line_comment());
        assert_eq!(d.text(), "foo");
        d.set_cursor(Position::new(0, 3), false);
        d.type_char('<');
        assert_eq!(d.text(), "foo<>");
        assert_eq!(d.cursor(), Position::new(0, 4));
        d.type_char('>');
        assert_eq!(d.text(), "foo<>");
        assert_eq!(d.cursor(), Position::new(0, 5));

        let mut pair = configured_doc(
            id,
            serde_json::json!({ "autoClosingPairs": [{ "open": "<", "close": ">" }] }),
            "<>",
        );
        pair.set_cursor(Position::new(0, 1), false);
        pair.delete_backward();
        assert_eq!(pair.text(), "");

        let mut quoted = configured_doc(
            id,
            serde_json::json!({ "autoClosingPairs": [{ "open": "\"", "close": "\"" }] }),
            "foo",
        );
        quoted.set_cursor(Position::new(0, 3), false);
        quoted.type_char('"');
        assert_eq!(quoted.text(), "foo\"");

        crate::model::syntax::set_runtime_language_configuration(id, None);
    }

    #[test]
    fn configured_on_enter_rules_apply() {
        let id = "bucode-doc-cfg-enter-test";
        let config = serde_json::json!({
            "onEnterRules": [
                {
                    "beforeText": "^\\s*///.*$",
                    "action": { "indentAction": 0, "appendText": "/// " }
                },
                { "beforeText": "^\\{$", "action": { "indentAction": 2 } },
                { "beforeText": "^\\s+\\.$", "action": { "indentAction": 3 } },
                {
                    "beforeText": "^\\s+;",
                    "previousLineText": "^\\s+\\.foo;",
                    "action": { "indentAction": 3 }
                },
                {
                    "beforeText": "^\\s+\\*/$",
                    "action": { "indentAction": 0, "removeText": 2 }
                },
                {
                    "beforeText": "^\\s*function\\b.*$",
                    "action": { "indentAction": 1 }
                }
            ]
        });
        let mut docs = configured_doc(id, config.clone(), "/// hi");
        docs.set_cursor(Position::new(0, 6), false);
        docs.insert_newline();
        assert_eq!(docs.text(), "/// hi\n/// ");
        assert_eq!(docs.cursor(), Position::new(1, 4));

        let mut block = configured_doc(id, config.clone(), "{");
        block.set_cursor(Position::new(0, 1), false);
        block.insert_newline();
        assert_eq!(block.text(), "{\n    \n");
        assert_eq!(block.cursor(), Position::new(1, 4));

        let mut outdent = configured_doc(id, config.clone(), "    .");
        outdent.set_cursor(Position::new(0, 5), false);
        outdent.insert_newline();
        assert_eq!(outdent.text(), "    .\n");
        assert_eq!(outdent.cursor(), Position::new(1, 0));

        let mut previous = configured_doc(id, config.clone(), "    .foo;\n    ;");
        previous.set_cursor(Position::new(1, 5), false);
        previous.insert_newline();
        assert_eq!(previous.text(), "    .foo;\n    ;\n");
        assert_eq!(previous.cursor(), Position::new(2, 0));

        let mut remove = configured_doc(id, config.clone(), "    */");
        remove.set_cursor(Position::new(0, 6), false);
        remove.insert_newline();
        assert_eq!(remove.text(), "    */\n  ");
        assert_eq!(remove.cursor(), Position::new(1, 2));

        let mut indent = configured_doc(id, config, "function main");
        indent.set_cursor(Position::new(0, 13), false);
        indent.insert_newline();
        assert_eq!(indent.text(), "function main\n    ");
        assert_eq!(indent.cursor(), Position::new(1, 4));

        crate::model::syntax::set_runtime_language_configuration(id, None);
    }

    #[test]
    fn configured_indentation_and_brackets_apply() {
        let id = "bucode-doc-cfg-indent-test";
        let config = serde_json::json!({
            "brackets": [["{", "}"], ["<", ">"]],
            "indentationRules": {
                "increaseIndentPattern": "^\\s*\\{$",
                "decreaseIndentPattern": "^\\s*\\}$"
            }
        });
        let mut open = configured_doc(id, config.clone(), "  {");
        open.set_cursor(Position::new(0, 3), false);
        open.insert_newline();
        assert_eq!(open.text(), "  {\n      ");
        assert_eq!(open.cursor(), Position::new(1, 6));

        let mut close = configured_doc(id, config.clone(), "      }");
        close.set_cursor(Position::new(0, 7), false);
        close.insert_newline();
        assert_eq!(close.text(), "      }\n  ");
        assert_eq!(close.cursor(), Position::new(1, 2));

        let mut between = configured_doc(id, config, "  {}");
        between.set_cursor(Position::new(0, 3), false);
        between.insert_newline();
        assert_eq!(between.text(), "  {\n      \n  }");
        assert_eq!(between.cursor(), Position::new(1, 6));

        let mut configured_bracket = configured_doc(
            id,
            serde_json::json!({ "brackets": [["<", ">"]] }),
            "x <",
        );
        configured_bracket.set_cursor(Position::new(0, 3), false);
        configured_bracket.insert_newline();
        assert_eq!(configured_bracket.text(), "x <\n    ");
        assert_eq!(configured_bracket.cursor(), Position::new(1, 4));

        crate::model::syntax::set_runtime_language_configuration(id, None);
    }

    #[test]
    fn configured_word_pattern_controls_word_selection() {
        let id = "bucode-doc-cfg-word-test";
        let mut d = configured_doc(
            id,
            serde_json::json!({ "wordPattern": "[^\\s]+" }),
            "foo-bar baz",
        );
        d.select_word_at(Position::new(0, 2));
        assert_eq!(d.selected_text(), "foo-bar");
        d.set_cursor(Position::new(0, 0), false);
        d.move_cursor(Motion::WordRight, false);
        assert_eq!(d.cursor(), Position::new(0, 7));
        crate::model::syntax::set_runtime_language_configuration(id, None);
    }

    #[test]
    fn snippet_mirror_and_repeated_stop_updates_are_atomic_for_undo_redo() {
        let mut d = doc("");
        assert!(d.insert_snippet("${1:name} = $1;", None));
        assert_eq!(d.text(), "name = name;");
        d.type_char('f');
        assert_eq!(d.text(), "f = f;");
        assert_eq!(d.cursor(), Position::new(0, 1));
        d.type_char('n');
        assert_eq!(d.text(), "fn = fn;");
        assert!(d.undo());
        assert_eq!(d.text(), "f = f;");
        assert_eq!(d.selection, Selection::new(Position::new(0, 1)));
        assert!(d.undo());
        assert_eq!(d.text(), "name = name;");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 4))
        );
        assert!(!d.snippet_active());
        assert!(d.redo());
        assert_eq!(d.text(), "f = f;");
        assert_eq!(d.cursor(), Position::new(0, 1));
        assert!(d.redo());
        assert_eq!(d.text(), "fn = fn;");
        assert_eq!(d.cursor(), Position::new(0, 2));

        // Editing the second occurrence also updates the first one in the
        // same undo entry.
        let mut second = doc("");
        assert!(second.insert_snippet("${1:name} = $1;", None));
        second.set_selection(Position::new(0, 7), Position::new(0, 11));
        second.type_char('f');
        assert_eq!(second.text(), "f = f;");
        assert!(second.undo());
        assert_eq!(second.text(), "name = name;");
        assert!(second.redo());
        assert_eq!(second.text(), "f = f;");

        // Transformed mirrors are reverted/reapplied with the main edit.
        let mut t = doc("");
        assert!(t.insert_snippet("${1:foo} ${1/(.*)/${1:/upcase}/}", None));
        assert_eq!(t.text(), "foo FOO");
        t.type_char('b');
        assert_eq!(t.text(), "b B");
        t.type_char('a');
        assert_eq!(t.text(), "ba BA");
        assert!(t.undo());
        assert_eq!(t.text(), "b B");
        assert!(t.undo());
        assert_eq!(t.text(), "foo FOO");
        assert_eq!(
            t.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 3))
        );
        assert!(t.redo());
        assert_eq!(t.text(), "b B");
        assert!(t.redo());
        assert_eq!(t.text(), "ba BA");

        // A mirror before the edited stop must still be restored atomically.
        let mut before = doc("");
        assert!(before.insert_snippet("${1/(.*)/${1:/upcase}/} $1", None));
        before.type_char('a');
        assert_eq!(before.text(), "A a");
        assert!(before.undo());
        assert_eq!(before.text(), " ");
        assert!(before.redo());
        assert_eq!(before.text(), "A a");
    }

    #[test]
    fn snippet_point_stop_edits_track_value_span_and_undo() {
        let mut d = doc("");
        assert!(d.insert_snippet("$1", None));
        d.type_char('a');
        d.type_char('b');
        d.type_char('c');
        assert_eq!(d.text(), "abc");
        assert_eq!(d.cursor(), Position::new(0, 3));
        d.delete_backward();
        assert_eq!(d.text(), "ab");
        assert_eq!(d.cursor(), Position::new(0, 2));
        assert!(d.undo());
        assert_eq!(d.text(), "abc");
        assert!(d.undo());
        assert_eq!(d.text(), "ab");
        assert!(d.undo());
        assert_eq!(d.text(), "a");
        assert!(d.undo());
        assert_eq!(d.text(), "");

        // Inserting in the middle of a non-collapsed placeholder keeps the
        // stop range covering the whole updated value.
        let mut inside = doc("");
        assert!(inside.insert_snippet("${1:abc}", None));
        inside.set_cursor(Position::new(0, 1), false);
        inside.type_char('X');
        assert_eq!(inside.text(), "aXbc");
        assert!(inside.snippet_active());
        inside.set_cursor(Position::new(0, 4), false);
        inside.type_char('!');
        assert_eq!(inside.text(), "aXbc!");
        assert!(inside.undo());
        assert_eq!(inside.text(), "aXbc");
        assert!(inside.undo());
        assert_eq!(inside.text(), "abc");
    }

    #[test]
    fn empty_snippet_deletes_nonempty_selection() {
        let mut d = doc("hello");
        d.set_selection(Position::new(0, 0), Position::new(0, 5));
        assert!(d.insert_snippet("", None));
        assert_eq!(d.text(), "");
        assert_eq!(d.cursor(), Position::new(0, 0));
        assert!(!d.snippet_active());
        assert!(d.undo());
        assert_eq!(d.text(), "hello");
        assert_eq!(
            d.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 5))
        );
    }

    #[test]
    fn toggle_line_comment_respects_indentation_no_indent_and_unicode_columns() {
        let mut indented = TextDocument::from_text(
            Some(PathBuf::from("a.rs")),
            "  let a = 1;\n\tlet b = 2;",
        );
        indented.set_selection(Position::new(0, 2), Position::new(1, 5));
        let before_selection = indented.selection;
        assert!(indented.toggle_line_comment());
        assert_eq!(indented.text(), "  // let a = 1;\n\t// let b = 2;");
        assert!(indented.toggle_line_comment());
        assert_eq!(indented.text(), "  let a = 1;\n\tlet b = 2;");
        assert_eq!(indented.selection, before_selection);

        let mut unicode = TextDocument::from_text(
            Some(PathBuf::from("a.rs")),
            "  // héllo",
        );
        unicode.set_cursor(Position::new(0, 10), false);
        assert!(unicode.toggle_line_comment());
        assert_eq!(unicode.text(), "  héllo");
        assert_eq!(unicode.cursor(), Position::new(0, 7));
        assert!(unicode.toggle_line_comment());
        assert_eq!(unicode.text(), "  // héllo");
        assert_eq!(unicode.cursor(), Position::new(0, 10));

        let id = "bucode-doc-cfg-comment-no-indent-test";
        let mut no_indent = configured_doc(
            id,
            serde_json::json!({
                "comments": { "lineComment": { "comment": "//", "noIndent": true } }
            }),
            "    code",
        );
        no_indent.set_cursor(Position::new(0, 4), false);
        assert!(no_indent.toggle_line_comment());
        assert_eq!(no_indent.text(), "//     code");
        assert_eq!(no_indent.cursor(), Position::new(0, 7));
        assert!(no_indent.toggle_line_comment());
        assert_eq!(no_indent.text(), "    code");
        assert_eq!(no_indent.cursor(), Position::new(0, 4));
        crate::model::syntax::set_runtime_language_configuration(id, None);
    }

    #[test]
    fn find_all_maps_unicode_case_folding_to_character_columns() {
        let d = doc("İx\nÄpfel äpfel");
        let x = d.find_all("x", false, 10);
        assert_eq!(x.len(), 1);
        assert_eq!(x[0].start, Position::new(0, 1));
        assert_eq!(x[0].end, Position::new(0, 2));
        let folded_i = d.find_all("i", false, 10);
        assert_eq!(folded_i.len(), 1);
        assert_eq!(folded_i[0].start, Position::new(0, 0));
        assert_eq!(folded_i[0].end, Position::new(0, 1));
        let x_cs = d.find_all("x", true, 10);
        assert_eq!(x_cs.len(), 1);
        assert_eq!(x_cs[0].start, Position::new(0, 1));
        assert_eq!(x_cs[0].end, Position::new(0, 2));

        let a = d.find_all("ä", false, 10);
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].start, Position::new(1, 0));
        assert_eq!(a[0].end, Position::new(1, 1));
        assert_eq!(a[1].start, Position::new(1, 6));
        assert_eq!(a[1].end, Position::new(1, 7));
        let a_cs = d.find_all("ä", true, 10);
        assert_eq!(a_cs.len(), 1);
        assert_eq!(a_cs[0].start, Position::new(1, 6));
        assert_eq!(a_cs[0].end, Position::new(1, 7));
        let limited = d.find_all("ä", false, 1);
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].start, Position::new(1, 0));

        let greek = doc("αβxγx");
        let matches = greek.find_all("x", true, 10);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].start, Position::new(0, 2));
        assert_eq!(matches[0].end, Position::new(0, 3));
        assert_eq!(matches[1].start, Position::new(0, 4));
        assert_eq!(matches[1].end, Position::new(0, 5));
    }

    #[test]
    fn col_of_byte_clamps_to_character_boundaries() {
        let line = "a😀b";
        assert_eq!(col_of_byte(line, 0), 0);
        assert_eq!(col_of_byte(line, 1), 1);
        assert_eq!(col_of_byte(line, 2), 1);
        assert_eq!(col_of_byte(line, 3), 1);
        assert_eq!(col_of_byte(line, 4), 1);
        assert_eq!(col_of_byte(line, 5), 2);
        assert_eq!(col_of_byte(line, 6), 3);
        assert_eq!(col_of_byte(line, 99), 3);
    }

    #[test]
    fn reload_from_disk_clears_goal_column() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-reload-goal-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        std::fs::write(&path, "12345\n1\n12345").unwrap();
        let mut d = TextDocument::open(&path).unwrap();
        d.set_cursor(Position::new(0, 4), false);
        d.move_cursor(Motion::Down, false);
        assert_eq!(d.cursor(), Position::new(1, 1));
        std::fs::write(&path, "1234567\n1\n1234567").unwrap();
        d.disk_mtime = None;
        assert!(d.reload_from_disk().unwrap());
        assert_eq!(d.cursor(), Position::new(1, 1));
        d.move_cursor(Motion::Down, false);
        assert_eq!(d.cursor(), Position::new(2, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn revert_from_disk_forces_reload_and_discards_edits() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-revert-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        std::fs::write(&path, "old\n").unwrap();
        let mut d = TextDocument::open(&path).unwrap();
        d.insert_text("dirty ");
        assert!(d.dirty);
        std::fs::write(&path, "new\n").unwrap();
        // Even when the recorded mtime matches the disk, the forced revert
        // still reloads.
        d.disk_mtime = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        assert_eq!(d.reload_from_disk().unwrap(), false);
        assert!(d.dirty);
        assert_eq!(d.revert_from_disk().unwrap(), true);
        assert_eq!(d.text(), "new\n");
        assert!(!d.dirty);
        assert!(!d.undo());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unicode_word_bracket_and_multichar_pair_helpers_use_character_columns() {
        let mut d = doc("héllo 世界_x");
        d.set_cursor(Position::new(0, 0), false);
        d.move_cursor(Motion::WordRight, false);
        assert_eq!(d.cursor(), Position::new(0, 5));
        d.move_cursor(Motion::WordRight, false);
        assert_eq!(d.cursor(), Position::new(0, 10));
        d.move_cursor(Motion::WordLeft, false);
        assert_eq!(d.cursor(), Position::new(0, 6));
        d.select_word_at(Position::new(0, 7));
        assert_eq!(d.selected_text(), "世界_x");

        let mut brackets = doc("é(中)è");
        brackets.set_cursor(Position::new(0, 1), false);
        assert_eq!(
            brackets.matching_bracket(),
            Some((Position::new(0, 1), Position::new(0, 3)))
        );
        brackets.set_cursor(Position::new(0, 4), false);
        assert_eq!(
            brackets.matching_bracket(),
            Some((Position::new(0, 1), Position::new(0, 3)))
        );

        let id = "bucode-doc-cfg-multichar-pair-test";
        let mut m = configured_doc(
            id,
            serde_json::json!({
                "autoClosingPairs": [{ "open": "<!--", "close": "-->" }]
            }),
            "",
        );
        for ch in "<!--".chars() {
            m.type_char(ch);
        }
        assert_eq!(m.text(), "<!---->");
        assert_eq!(m.cursor(), Position::new(0, 4));
        crate::model::syntax::set_runtime_language_configuration(id, None);
    }

    #[test]
    fn linked_editing_mirrors_typing_replacement_and_undo_redo() {
        let mut d = doc("foo = foo;");
        assert!(d.set_linked_editing(
            &[
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 6), Position::new(0, 9)),
            ],
            Some("^[A-Za-z_][A-Za-z0-9_]*$"),
        ));
        d.set_cursor(Position::new(0, 3), false);
        d.type_char('x');
        assert_eq!(d.text(), "foox = foox;");
        assert_eq!(d.cursor(), Position::new(0, 4));
        assert_eq!(
            d.linked_editing_ranges(),
            vec![
                (Position::new(0, 0), Position::new(0, 4)),
                (Position::new(0, 7), Position::new(0, 11)),
            ]
        );
        assert!(d.undo());
        assert_eq!(d.text(), "foo = foo;");
        assert_eq!(
            d.linked_editing_ranges(),
            vec![
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 6), Position::new(0, 9)),
            ]
        );
        assert!(d.redo());
        assert_eq!(d.text(), "foox = foox;");
        assert_eq!(
            d.linked_editing_ranges(),
            vec![
                (Position::new(0, 0), Position::new(0, 4)),
                (Position::new(0, 7), Position::new(0, 11)),
            ]
        );

        // Replacing the reference selection mirrors the whole new value.
        d.set_selection(Position::new(0, 0), Position::new(0, 4));
        d.insert_text("bar");
        assert_eq!(d.text(), "bar = bar;");
        assert_eq!(
            d.linked_editing_ranges(),
            vec![
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 6), Position::new(0, 9)),
            ]
        );
        d.delete_backward();
        assert_eq!(d.text(), "ba = ba;");
        assert_eq!(
            d.linked_editing_ranges(),
            vec![
                (Position::new(0, 0), Position::new(0, 2)),
                (Position::new(0, 5), Position::new(0, 7)),
            ]
        );
    }

    #[test]
    fn linked_editing_grows_at_edges_and_clears_on_pattern_mismatch() {
        let mut d = doc("foo foo");
        assert!(d.set_linked_editing(
            &[
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 4), Position::new(0, 7)),
            ],
            Some("^[a-z]+$"),
        ));
        d.set_cursor(Position::new(0, 0), false);
        d.insert_text("x");
        assert_eq!(d.text(), "xfoo xfoo");
        assert_eq!(
            d.linked_editing_ranges(),
            vec![
                (Position::new(0, 0), Position::new(0, 4)),
                (Position::new(0, 5), Position::new(0, 9)),
            ]
        );
        d.set_cursor(Position::new(0, 1), false);
        d.insert_text("!");
        assert_eq!(d.text(), "x!foo xfoo");
        assert!(!d.linked_editing_active());
        assert!(d.linked_editing_ranges().is_empty());
    }

    #[test]
    fn linked_editing_rejects_invalid_ranges_and_clears_on_outside_edits() {
        let mut d = doc("aaaaa");
        assert!(!d.set_linked_editing(&[], None));
        assert!(!d.set_linked_editing(
            &[(
                Position::new(0, 0),
                Position::new(0, 3),
            )],
            Some("("),
        ));
        assert!(!d.set_linked_editing(
            &[
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 2), Position::new(0, 5)),
            ],
            None,
        ));
        let mut o = doc("foo foo");
        assert!(!o.set_linked_editing(
            &[
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 4), Position::new(0, 6)),
            ],
            None,
        ));
        assert!(o.set_linked_editing(
            &[
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 4), Position::new(0, 7)),
            ],
            None,
        ));
        o.set_cursor(Position::new(0, 4), false);
        o.type_char('x');
        assert_eq!(o.text(), "foo xfoo");
        assert!(!o.linked_editing_active());

        // Editing a mirror range also ends linked editing.
        let mut m = doc("foo foo");
        assert!(m.set_linked_editing(
            &[
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 4), Position::new(0, 7)),
            ],
            None,
        ));
        m.set_cursor(Position::new(0, 5), false);
        m.type_char('x');
        assert_eq!(m.text(), "foo fxoo");
        assert!(!m.linked_editing_active());
    }

}
