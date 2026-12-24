//! The text document: lines, selections, cursors, edits, undo/redo, find.
//!
//! Plain data with no UI dependency, so its tests run in milliseconds.
//! Columns are character indices within a line; byte offsets exist only at the
//! file boundary. Lines are split on `\n`; joining them with `\n` restores the
//! exact text.

use std::path::{Path, PathBuf};

use super::syntax::{Language, SyntaxHighlighter, Token};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Coalesce {
    None,
    Insert,
    Backspace,
    Delete,
}

#[derive(Clone, Debug)]
struct UndoEntry {
    start: Position,
    old_text: String,
    new_text: String,
    before: Selection,
    after: Selection,
    coalesce: Coalesce,
}

#[derive(Clone, Debug)]
pub struct FindMatch {
    pub start: Position,
    pub end: Position,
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
    lines: Vec<String>,
    undo: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
    syntax: SyntaxHighlighter,
    goal_col: Option<usize>,
    saved_hash: u64,
}

fn hash_text(text: &str) -> u64 {
    // FNV-1a: cheap and deterministic; only used to know whether the buffer
    // matches the last saved text.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in text.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn normalize_newlines(text: &str) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.to_string()
    }
}

pub fn byte_of_col(line: &str, col: usize) -> usize {
    line.char_indices()
        .nth(col)
        .map(|(b, _)| b)
        .unwrap_or(line.len())
}

pub fn col_of_byte(line: &str, byte: usize) -> usize {
    let byte = byte.min(line.len());
    line[..byte].chars().count()
}

/// Display column of a character column, expanding tabs to the next tab stop.
pub fn display_col(line: &str, raw_col: usize) -> usize {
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
    if !text.contains('\t') {
        return text.to_string();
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
    out
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl TextDocument {
    pub fn empty() -> Self {
        Self::from_text(None, "")
    }

    pub fn from_text(path: Option<PathBuf>, text: &str) -> Self {
        let text = normalize_newlines(text);
        let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
        let language = path
            .as_deref()
            .map(Language::from_path)
            .unwrap_or(Language::Plain);
        let mut syntax = SyntaxHighlighter::new(language);
        syntax.reset(lines.len());
        let saved_hash = hash_text(&text);
        TextDocument {
            path,
            language,
            selection: Selection::new(Position::default()),
            dirty: false,
            version: 0,
            lines,
            undo: Vec::new(),
            redo: Vec::new(),
            syntax,
            goal_col: None,
            saved_hash,
        }
    }

    pub fn open(path: &Path) -> std::io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        Ok(Self::from_text(Some(path.to_path_buf()), &text))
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
        self.lines.len()
    }

    pub fn line(&self, i: usize) -> &str {
        self.lines.get(i).map(String::as_str).unwrap_or("")
    }

    pub fn line_len(&self, i: usize) -> usize {
        self.line(i).chars().count()
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn cursor(&self) -> Position {
        self.selection.cursor
    }

    pub fn selected_range(&self) -> Option<(Position, Position)> {
        self.selection.range()
    }

    pub fn slice(&self, start: Position, end: Position) -> String {
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let sl = start.line.min(self.lines.len().saturating_sub(1));
        let el = end.line.min(self.lines.len().saturating_sub(1));
        if sl == el {
            let chars: Vec<char> = self.lines[sl].chars().collect();
            let s = start.col.min(chars.len());
            let e = end.col.clamp(s, chars.len());
            return chars[s..e].iter().collect();
        }
        let mut out = String::new();
        let first: String = self.lines[sl].chars().skip(start.col).collect();
        out.push_str(&first);
        for i in sl + 1..el {
            out.push('\n');
            out.push_str(&self.lines[i]);
        }
        out.push('\n');
        let last: String = self.lines[el].chars().take(end.col).collect();
        out.push_str(&last);
        out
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

    pub fn find_all(&self, query: &str, case_sensitive: bool, limit: usize) -> Vec<FindMatch> {
        let mut out = Vec::new();
        if query.is_empty() {
            return out;
        }
        let needle = if case_sensitive {
            query.to_string()
        } else {
            query.to_lowercase()
        };
        for (li, line) in self.lines.iter().enumerate() {
            let hay = if case_sensitive {
                line.clone()
            } else {
                line.to_lowercase()
            };
            let mut from = 0;
            while from <= hay.len() {
                let Some(rel) = hay[from..].find(&needle) else {
                    break;
                };
                let bstart = from + rel;
                let bend = bstart + needle.len();
                let start_col = hay[..bstart].chars().count();
                let end_col = hay[..bend].chars().count();
                out.push(FindMatch {
                    start: Position::new(li, start_col),
                    end: Position::new(li, end_col),
                });
                if out.len() >= limit {
                    return out;
                }
                from = bend.max(bstart + 1);
            }
        }
        out
    }

    // ---- syntax -----------------------------------------------------------

    pub fn highlight_line(&mut self, idx: usize) -> Vec<Token> {
        self.syntax.tokens_for(&self.lines, idx).to_vec()
    }

    pub fn set_language(&mut self, lang: Language) {
        self.language = lang;
        self.syntax.set_language(lang, self.lines.len());
    }

    // ---- cursor movement --------------------------------------------------

    fn break_coalesce(&mut self) {
        if let Some(last) = self.undo.last_mut() {
            last.coalesce = Coalesce::None;
        }
    }

    fn clamp_pos(&self, pos: Position) -> Position {
        let line = pos.line.min(self.lines.len().saturating_sub(1));
        let col = pos.col.min(self.line_len(line));
        Position::new(line, col)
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

    pub fn move_cursor(&mut self, motion: Motion, extend: bool) {
        self.break_coalesce();
        let old = self.selection.cursor;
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
                } else if old.line + 1 < self.lines.len() {
                    Position::new(old.line + 1, 0)
                } else {
                    old
                }
            }
            Motion::Up => {
                let g = self.goal_col.unwrap_or(old.col);
                goal = Some(g);
                if old.line > 0 {
                    Position::new(old.line - 1, g.min(self.line_len(old.line - 1)))
                } else {
                    Position::new(0, g.min(self.line_len(0)))
                }
            }
            Motion::Down => {
                let g = self.goal_col.unwrap_or(old.col);
                goal = Some(g);
                if old.line + 1 < self.lines.len() {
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
                let last = self.lines.len() - 1;
                Position::new(last, self.line_len(last))
            }
            Motion::PageUp(n) => {
                let target = old.line.saturating_sub(n.max(1));
                Position::new(target, old.col.min(self.line_len(target)))
            }
            Motion::PageDown(n) => {
                let target = (old.line + n.max(1)).min(self.lines.len() - 1);
                Position::new(target, old.col.min(self.line_len(target)))
            }
        };
        let new = self.clamp_pos(new);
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
            let chars: Vec<char> = self.lines[pos.line].chars().collect();
            let mut i = pos.col;
            while i > 0 && !is_word_char(chars[i - 1]) {
                i -= 1;
            }
            while i > 0 && is_word_char(chars[i - 1]) {
                i -= 1;
            }
            if i == pos.col {
                i = pos.col - 1;
            }
            return Position::new(pos.line, i);
        }
    }

    fn word_right(&self, mut pos: Position) -> Position {
        let mut guard = 0;
        loop {
            guard += 1;
            if guard > 100_000 {
                return pos;
            }
            if pos.col >= self.line_len(pos.line) {
                if pos.line + 1 >= self.lines.len() {
                    return pos;
                }
                pos = Position::new(pos.line + 1, 0);
                continue;
            }
            let chars: Vec<char> = self.lines[pos.line].chars().collect();
            let mut i = pos.col;
            let len = chars.len();
            // skip punctuation/whitespace, then move to the end of the next word
            while i < len && !is_word_char(chars[i]) {
                i += 1;
            }
            while i < len && is_word_char(chars[i]) {
                i += 1;
            }
            if i == pos.col {
                i = (pos.col + 1).min(len);
            }
            return Position::new(pos.line, i);
        }
    }

    pub fn select_all(&mut self) {
        let last = self.lines.len() - 1;
        self.selection = Selection::between(
            Position::new(0, 0),
            Position::new(last, self.line_len(last)),
        );
        self.goal_col = None;
        self.break_coalesce();
    }

    pub fn select_word_at(&mut self, pos: Position) {
        let pos = self.clamp_pos(pos);
        let chars: Vec<char> = self.lines[pos.line].chars().collect();
        let len = chars.len();
        if len == 0 {
            self.set_cursor(pos, false);
            return;
        }
        let idx = pos.col.min(len.saturating_sub(1));
        let (mut s, mut e);
        if is_word_char(chars[idx]) {
            s = idx;
            e = idx + 1;
            while s > 0 && is_word_char(chars[s - 1]) {
                s -= 1;
            }
            while e < len && is_word_char(chars[e]) {
                e += 1;
            }
        } else if chars[idx].is_whitespace() {
            s = idx;
            e = idx + 1;
            while s > 0 && chars[s - 1].is_whitespace() {
                s -= 1;
            }
            while e < len && chars[e].is_whitespace() {
                e += 1;
            }
        } else {
            s = idx;
            e = idx + 1;
            while s > 0 && !is_word_char(chars[s - 1]) && !chars[s - 1].is_whitespace() {
                s -= 1;
            }
            while e < len && !is_word_char(chars[e]) && !chars[e].is_whitespace() {
                e += 1;
            }
        }
        self.selection = Selection::between(Position::new(pos.line, s), Position::new(pos.line, e));
        self.goal_col = None;
        self.break_coalesce();
    }

    pub fn select_line_at(&mut self, line: usize) {
        let line = line.min(self.lines.len().saturating_sub(1));
        let anchor = Position::new(line, 0);
        let cursor = if line + 1 < self.lines.len() {
            Position::new(line + 1, 0)
        } else {
            Position::new(line, self.line_len(line))
        };
        self.selection = Selection::between(anchor, cursor);
        self.goal_col = None;
        self.break_coalesce();
    }

    // ---- editing ----------------------------------------------------------

    fn end_of_text(start: Position, text: &str) -> Position {
        let newlines = text.matches('\n').count();
        if newlines == 0 {
            Position::new(start.line, start.col + text.chars().count())
        } else {
            let last = text.rsplit('\n').next().unwrap_or("");
            Position::new(start.line + newlines, last.chars().count())
        }
    }

    /// Low-level replace of `[start, end)` with `text`: no undo, no selection.
    fn replace_span(&mut self, start: Position, end: Position, text: &str) {
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let sl = start.line.min(self.lines.len().saturating_sub(1));
        let el = end.line.min(self.lines.len().saturating_sub(1));
        let before: String = self.lines[sl].chars().take(start.col).collect();
        let after: String = self.lines[el].chars().skip(end.col).collect();
        let parts: Vec<&str> = text.split('\n').collect();
        let mut replacement: Vec<String> = Vec::with_capacity(parts.len());
        if parts.len() == 1 {
            replacement.push(format!("{before}{}{after}", parts[0]));
        } else {
            replacement.push(format!("{before}{}", parts[0]));
            for p in &parts[1..parts.len() - 1] {
                replacement.push((*p).to_string());
            }
            replacement.push(format!("{}{after}", parts[parts.len() - 1]));
        }
        self.lines.splice(sl..=el, replacement);
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.version = self.version.wrapping_add(1);
        self.syntax.on_lines_changed(self.lines.len(), sl);
    }

    fn update_dirty(&mut self) {
        self.dirty = hash_text(&self.text()) != self.saved_hash;
    }

    fn commit(
        &mut self,
        start: Position,
        end: Position,
        text: &str,
        selection_after: Selection,
        coalesce: Coalesce,
    ) {
        let (start, end) = if start <= end {
            (start, end)
        } else {
            (end, start)
        };
        let start = Position::new(
            start.line.min(self.lines.len() - 1),
            start.col.min(self.line_len(start.line)),
        );
        let end = Position::new(
            end.line.min(self.lines.len() - 1),
            end.col.min(self.line_len(end.line)),
        );
        let old_text = self.slice(start, end);
        self.redo.clear();
        let mut merged = false;
        if let Some(last) = self.undo.last_mut() {
            match coalesce {
                Coalesce::Insert
                    if last.coalesce == Coalesce::Insert && last.new_text.len() < 4096 =>
                {
                    if Self::end_of_text(last.start, &last.new_text) == start && start == end {
                        last.new_text.push_str(text);
                        last.after = selection_after;
                        merged = true;
                    }
                }
                Coalesce::Backspace
                    if last.coalesce == Coalesce::Backspace && last.new_text.is_empty() =>
                {
                    if last.start == end {
                        last.old_text = format!("{old_text}{}", last.old_text);
                        last.start = start;
                        last.after = selection_after;
                        merged = true;
                    }
                }
                Coalesce::Delete
                    if last.coalesce == Coalesce::Delete && last.new_text.is_empty() =>
                {
                    if last.start == start {
                        last.old_text.push_str(&old_text);
                        last.after = selection_after;
                        merged = true;
                    }
                }
                _ => {}
            }
        }
        if !merged {
            self.undo.push(UndoEntry {
                start,
                old_text,
                new_text: text.to_string(),
                before: self.selection,
                after: selection_after,
                coalesce: if text.is_empty() { coalesce } else { coalesce },
            });
            if self.undo.len() > 2000 {
                self.undo.remove(0);
            }
        }
        self.replace_span(start, end, text);
        self.dirty = true;
        self.selection = Selection::between(
            self.clamp_pos(selection_after.anchor),
            self.clamp_pos(selection_after.cursor),
        );
        self.goal_col = None;
    }

    pub fn insert_text(&mut self, text: &str) {
        let text = normalize_newlines(text);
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

    fn matching_close(ch: char) -> Option<char> {
        match ch {
            '(' => Some(')'),
            '[' => Some(']'),
            '{' => Some('}'),
            '"' => Some('"'),
            '\'' => Some('\''),
            '`' => Some('`'),
            _ => None,
        }
    }

    fn is_closing(ch: char) -> bool {
        matches!(ch, ')' | ']' | '}' | '"' | '\'' | '`')
    }

    /// Typing a character from the keyboard: auto-closes brackets and quotes,
    /// overtypes a matching closing character, and otherwise inserts normally.
    pub fn type_char(&mut self, ch: char) {
        if let Some((s, e)) = self.selected_range() {
            let text = ch.to_string();
            let after = Self::end_of_text(s, &text);
            self.commit(s, e, &text, Selection::new(after), Coalesce::None);
            return;
        }
        let c = self.cursor();
        let chars: Vec<char> = self.line(c.line).chars().collect();
        let next = chars.get(c.col).copied();
        let prev = c.col.checked_sub(1).and_then(|i| chars.get(i).copied());

        if Self::is_closing(ch) && next == Some(ch) {
            self.set_cursor(Position::new(c.line, c.col + 1), false);
            return;
        }
        if let Some(closer) = Self::matching_close(ch) {
            let quote = matches!(ch, '"' | '\'' | '`');
            let before_ok = !quote || !prev.is_some_and(|p| p.is_alphanumeric() || p == '_');
            let after_ok = match next {
                None => true,
                Some(n) => {
                    n.is_whitespace()
                        || matches!(n, ')' | ']' | '}' | ',' | ';' | ':' | '.')
                        || (quote && n == closer)
                }
            };
            if before_ok && after_ok {
                let text: String = [ch, closer].iter().collect();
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
        let prefix = match self.language {
            Language::Rust
            | Language::C
            | Language::Cpp
            | Language::Go
            | Language::Java
            | Language::JavaScript
            | Language::TypeScript
            | Language::Json => "// ",
            Language::Python | Language::Shell | Language::Toml | Language::Yaml => "# ",
            _ => return false,
        };
        let prefix_core = prefix.trim_end();
        let (first, last) = match self.selected_range() {
            Some((s, e)) => {
                let mut last = e.line;
                if e.col == 0 && e.line > s.line {
                    last -= 1;
                }
                (s.line, last)
            }
            None => (self.cursor().line, self.cursor().line),
        };
        let line_count = last - first + 1;
        let non_empty: Vec<usize> = (first..=last)
            .filter(|&i| !self.lines[i].trim().is_empty())
            .collect();
        let all_commented = !non_empty.is_empty()
            && non_empty
                .iter()
                .all(|&i| self.lines[i].trim_start().starts_with(prefix_core));

        let start = Position::new(first, 0);
        let end = Position::new(last, self.line_len(last));
        let old = self.slice(start, end);
        let mut removed = vec![0usize; line_count];
        let new_lines: Vec<String> = old
            .split('\n')
            .enumerate()
            .map(|(k, line)| {
                if all_commented {
                    if let Some(pos) = line.find(prefix_core) {
                        let mut cut = pos + prefix_core.len();
                        if line[cut..].starts_with(' ') {
                            cut += 1;
                        }
                        removed[k] = cut;
                        format!("{}{}", &line[..pos], &line[cut..])
                    } else {
                        line.to_string()
                    }
                } else {
                    format!("{prefix}{line}")
                }
            })
            .collect();
        let new = new_lines.join("\n");
        let adjust = |p: Position| -> Position {
            if p.line < first || p.line > last {
                return p;
            }
            let k = p.line - first;
            if all_commented {
                Position::new(p.line, p.col.saturating_sub(removed[k]))
            } else {
                Position::new(p.line, p.col + prefix.chars().count())
            }
        };
        let anchor = adjust(self.selection.anchor);
        let cursor = adjust(self.selection.cursor);
        self.commit(
            start,
            end,
            &new,
            Selection::between(anchor, cursor),
            Coalesce::None,
        );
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
        let line = &self.lines[s.line];
        let leading: String = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let before_cursor: String = line.chars().take(s.col).collect();
        let trimmed = before_cursor.trim_end();
        let opens = trimmed.ends_with('{')
            || trimmed.ends_with('(')
            || trimmed.ends_with('[')
            || (self.language == Language::Python && trimmed.ends_with(':'));
        let extra = if opens { INDENT } else { "" };
        let next_char = line.chars().nth(s.col);
        let closes = matches!(next_char, Some('}' | ')' | ']'));
        let indent_cols = leading.chars().count() + extra.chars().count();
        if opens && closes {
            let text = format!("\n{leading}{extra}\n{leading}");
            let cursor = Position::new(s.line + 1, indent_cols);
            self.commit(s, e, &text, Selection::new(cursor), Coalesce::None);
        } else {
            let text = format!("\n{leading}{extra}");
            let cursor = Position::new(s.line + 1, indent_cols);
            self.commit(s, e, &text, Selection::new(cursor), Coalesce::None);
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
            // Backspace between an empty pair deletes both characters.
            let chars: Vec<char> = self.lines[c.line].chars().collect();
            let prev = chars.get(c.col - 1).copied();
            let next = chars.get(c.col).copied();
            let is_pair = matches!(
                (prev, next),
                (Some('('), Some(')'))
                    | (Some('['), Some(']'))
                    | (Some('{'), Some('}'))
                    | (Some('"'), Some('"'))
                    | (Some('\''), Some('\''))
                    | (Some('`'), Some('`'))
            );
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
        } else if c.line + 1 < self.lines.len() {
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
        let chars: Vec<char> = self.lines[c.line].chars().collect();
        let mut i = c.col;
        while i > 0 && !is_word_char(chars[i - 1]) {
            i -= 1;
        }
        while i > 0 && is_word_char(chars[i - 1]) {
            i -= 1;
        }
        if i == c.col {
            i = c.col - 1;
        }
        let start = Position::new(c.line, i);
        self.commit(start, c, "", Selection::new(start), Coalesce::None);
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
                    } else if p.line > last {
                        Position::new(p.line, p.col)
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

    pub fn undo(&mut self) -> bool {
        let Some(entry) = self.undo.pop() else {
            return false;
        };
        let end_new = Self::end_of_text(entry.start, &entry.new_text);
        self.replace_span(entry.start, end_new, &entry.old_text);
        self.selection = Selection::between(
            self.clamp_pos(entry.before.anchor),
            self.clamp_pos(entry.before.cursor),
        );
        self.redo.push(UndoEntry {
            coalesce: Coalesce::None,
            ..entry
        });
        self.goal_col = None;
        self.update_dirty();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(entry) = self.redo.pop() else {
            return false;
        };
        let end_old = Self::end_of_text(entry.start, &entry.old_text);
        self.replace_span(entry.start, end_old, &entry.new_text);
        self.selection = Selection::between(
            self.clamp_pos(entry.after.anchor),
            self.clamp_pos(entry.after.cursor),
        );
        self.undo.push(UndoEntry {
            coalesce: Coalesce::None,
            ..entry
        });
        self.goal_col = None;
        self.update_dirty();
        true
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    // ---- saving -----------------------------------------------------------

    pub fn save(&mut self) -> std::io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "no path",
            ));
        };
        let text = self.text();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(&path, text.as_bytes())?;
        self.saved_hash = hash_text(&text);
        self.dirty = false;
        Ok(())
    }

    pub fn save_as(&mut self, path: PathBuf) -> std::io::Result<()> {
        self.path = Some(path.clone());
        self.language = Language::from_path(&path);
        self.syntax.set_language(self.language, self.lines.len());
        self.save()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> TextDocument {
        TextDocument::from_text(None, text)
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
    fn insert_newline_splits_lines() {
        let mut d = doc("let x = 1;");
        d.set_cursor(Position::new(0, 3), false);
        d.insert_newline();
        assert_eq!(d.text(), "let\n x = 1;");
        assert_eq!(d.cursor(), Position::new(1, 0));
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
    fn saving_clears_dirty_and_undo_restores_dirty() {
        let dir = std::env::temp_dir().join(format!("bucode-doc-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.txt");
        std::fs::write(&path, "one").unwrap();
        let mut d = TextDocument::open(&path).unwrap();
        assert!(!d.dirty);
        let end = crate::model::document::Position::new(0, d.line_len(0));
        d.set_cursor(end, false);
        d.insert_text("!");
        assert!(d.dirty);
        d.save().unwrap();
        assert!(!d.dirty);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one!");
        d.undo();
        assert_eq!(d.text(), "one");
        assert!(d.dirty);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
