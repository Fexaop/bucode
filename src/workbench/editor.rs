//! The editor area: tabs, breadcrumbs, the virtualized text view, cursor,
//! selection, find widget, and keyboard/mouse handling for editing.

use std::collections::HashMap;

use blenderui::prelude::*;

use std::rc::Rc;

use crate::model::document::{
    FindMatch, Motion, Position, TAB_WIDTH, byte_of_col, char_col_from_utf16, display_col,
    expand_tabs_with_width,
};
use crate::model::keymap::{Chord, Lookup, normalize_key};
use crate::model::settings::Theme;
use crate::model::syntax::{Language, TokenKind};
use crate::model::theme::ColorTheme;

use super::LINE_H;
use super::{
    FindCache, FocusArea, OpenDoc, Overlay, ScopeSymbolCache, SidebarView, TEXT_PAD, Workbench,
};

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

/// Append a styled text slice to a rendered row, expanding tabs relative to
/// the current display column.
fn push_styled_text(
    spans: &mut Vec<AnyElement>,
    disp: &mut usize,
    text: &str,
    style: Option<SpanStyle>,
) {
    if text.is_empty() {
        return;
    }
    let (expanded, next) = expand_tabs_with_width(text, *disp);
    *disp = next;
    if expanded.is_empty() {
        return;
    }
    match style.unwrap_or(SpanStyle::Inherit) {
        SpanStyle::Inherit => spans.push(expanded.into_any_element()),
        SpanStyle::Class(c) => spans.push(span().class(c).child(expanded).into_any_element()),
    }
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
    } else if pos.line == at.line && pos.col > at.col {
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
    if (pos.line, pos.col) < (end.line, end.col) {
        return;
    }
    if pos.line == end.line {
        pos.line = start.line;
        pos.col = start.col + (pos.col - end.col);
    } else if pos.line > end.line {
        pos.line -= end.line - start.line;
    }
}

/// Deduplicate multi-cursor results, restore the primary cursor, and store
/// the remaining positions as extra cursors.
fn finish_multi_cursors(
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

/// Style group for adjacent tokens that share the same color in every theme.
/// `Inherit` means the token uses `.code-line`'s own color and can be emitted
/// as a bare text run instead of a styled element.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SpanStyle {
    Inherit,
    Class(&'static str),
}

fn token_style(kind: TokenKind) -> SpanStyle {
    match kind {
        TokenKind::Operator | TokenKind::Punctuation => SpanStyle::Inherit,
        TokenKind::Function | TokenKind::Macro => SpanStyle::Class("tk-function"),
        TokenKind::Property | TokenKind::Variable => SpanStyle::Class("tk-property"),
        TokenKind::Constant | TokenKind::Link => SpanStyle::Class("tk-constant"),
        _ => SpanStyle::Class(token_class(kind)),
    }
}

/// Minimap bar colors derived from the active color theme's token variables.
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

        if self.hover.is_some() {
            if e.keystroke.key == "Escape" {
                self.hover = None;
                cx.notify();
                return;
            }
            self.hover = None;
        }
        if self.completion.is_some() && self.completion_key(e, cx) {
            return;
        }
        if self.signature_help.is_some() && self.signature_help_key(e, cx) {
            return;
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
            FocusArea::ScmInput => self.scm_key(e, window, cx),
            FocusArea::Settings => self.settings_key(e, cx),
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
                self.execute_command(&cmd, window, cx);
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
                            self.execute_command(&cmd, window, cx);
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
            open.doc.move_cursor(motion, extend);
        }
        self.signature_help = None;
        self.ensure_cursor_visible();
    }

    fn multi_insert_text(&mut self, text: &str) {
        let Some(open) = self.active_doc_mut() else { return };
        if open.extra_cursors.is_empty() {
            if text.chars().count() == 1 {
                open.doc.type_char(text.chars().next().unwrap());
            } else {
                open.doc.insert_text(text);
            }
            return;
        }
        let primary = open.doc.cursor();
        open.doc.set_cursor(primary, false);
        let mut all = vec![primary];
        for &p in &open.extra_cursors {
            if p != primary && !all.contains(&p) {
                all.push(p);
            }
        }
        all.sort_by_key(|p| (p.line, p.col));
        let mut results: Vec<(Position, bool)> = Vec::with_capacity(all.len());
        for &pos in all.iter().rev() {
            open.doc.set_cursor(pos, false);
            open.doc.insert_text(text);
            let after = open.doc.cursor();
            for (r, _) in results.iter_mut() {
                shift_position_insert(r, pos, text);
            }
            results.push((after, pos == primary));
        }
        finish_multi_cursors(open, results, primary);
    }

    fn multi_delete_backward(&mut self) {
        let Some(open) = self.active_doc_mut() else { return };
        if open.extra_cursors.is_empty() {
            open.doc.delete_backward();
            return;
        }
        let primary = open.doc.cursor();
        open.doc.set_cursor(primary, false);
        let mut all = vec![primary];
        for &p in &open.extra_cursors {
            if p != primary && !all.contains(&p) {
                all.push(p);
            }
        }
        all.sort_by_key(|p| (p.line, p.col));
        let mut results: Vec<(Position, bool)> = Vec::with_capacity(all.len());
        for &pos in all.iter().rev() {
            open.doc.set_cursor(pos, false);
            open.doc.delete_backward();
            let after = open.doc.cursor();
            if after != pos {
                for (r, _) in results.iter_mut() {
                    shift_position_delete(r, after, pos);
                }
            }
            results.push((after, pos == primary));
        }
        finish_multi_cursors(open, results, primary);
    }

    fn multi_delete_forward(&mut self) {
        let Some(open) = self.active_doc_mut() else { return };
        if open.extra_cursors.is_empty() {
            open.doc.delete_forward();
            return;
        }
        let primary = open.doc.cursor();
        open.doc.set_cursor(primary, false);
        let mut all = vec![primary];
        for &p in &open.extra_cursors {
            if p != primary && !all.contains(&p) {
                all.push(p);
            }
        }
        all.sort_by_key(|p| (p.line, p.col));
        let mut results: Vec<(Position, bool)> = Vec::with_capacity(all.len());
        for &pos in all.iter().rev() {
            let line_len = open.doc.line_len(pos.line);
            let line_count = open.doc.line_count();
            let end = if pos.col < line_len {
                Position::new(pos.line, pos.col + 1)
            } else if pos.line + 1 < line_count {
                Position::new(pos.line + 1, 0)
            } else {
                pos
            };
            open.doc.set_cursor(pos, false);
            open.doc.delete_forward();
            let after = open.doc.cursor();
            if end != pos {
                for (r, _) in results.iter_mut() {
                    shift_position_delete(r, pos, end);
                }
            }
            results.push((after, pos == primary));
        }
        finish_multi_cursors(open, results, primary);
    }

    /// Move all cursors for plain arrow/Home/End keys when extra cursors exist.
    /// Returns false when there are no extra cursors or the key is not handled.
    fn multi_move_key(&mut self, key: &str) -> bool {
        let Some(open) = self.active_doc_mut() else { return false };
        if open.extra_cursors.is_empty() {
            return false;
        }
        let primary = open.doc.cursor();
        open.doc.set_cursor(primary, false);
        let mut all = vec![primary];
        for &p in &open.extra_cursors {
            if p != primary && !all.contains(&p) {
                all.push(p);
            }
        }
        let line_count = open.doc.line_count();
        let mut results: Vec<(Position, bool)> = Vec::with_capacity(all.len());
        for pos in all {
            let mut p = pos;
            match key {
                "Left" => {
                    if p.col > 0 {
                        p.col -= 1;
                    } else if p.line > 0 {
                        p.line -= 1;
                        p.col = open.doc.line_len(p.line);
                    }
                }
                "Right" => {
                    let len = open.doc.line_len(p.line);
                    if p.col < len {
                        p.col += 1;
                    } else if p.line + 1 < line_count {
                        p.line += 1;
                        p.col = 0;
                    }
                }
                "Up" => {
                    if p.line > 0 {
                        p.line -= 1;
                        p.col = p.col.min(open.doc.line_len(p.line));
                    }
                }
                "Down" => {
                    if p.line + 1 < line_count {
                        p.line += 1;
                        p.col = p.col.min(open.doc.line_len(p.line));
                    }
                }
                "Home" => p.col = 0,
                "End" => p.col = open.doc.line_len(p.line),
                _ => return false,
            }
            results.push((p, pos == primary));
        }
        finish_multi_cursors(open, results, primary);
        true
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

        if !ctrl && !alt && !shift && self.multi_move_key(key) {
            self.signature_help = None;
            self.ensure_cursor_visible();
            cx.notify();
            return;
        }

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
                    if let Some(open) = self.active_doc_mut() {
                        open.doc.delete_word_backward();
                    }
                    self.ensure_cursor_visible();
                }
                "delete" => {
                    if let Some(open) = self.active_doc_mut() {
                        open.doc.delete_forward();
                    }
                    self.ensure_cursor_visible();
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
                _ => {}
            }
            return;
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
                if self
                    .active_doc()
                    .map(|o| !o.extra_cursors.is_empty())
                    .unwrap_or(false)
                {
                    self.multi_insert_text("\n");
                } else if let Some(open) = self.active_doc_mut() {
                    open.doc.insert_newline();
                }
                self.ensure_cursor_visible();
            }
            "BackSpace" => {
                self.signature_help = None;
                self.multi_delete_backward();
                self.ensure_cursor_visible();
            }
            "Delete" => {
                self.signature_help = None;
                self.multi_delete_forward();
                self.ensure_cursor_visible();
            }
            "Tab" => {
                self.signature_help = None;
                if let Some(open) = self.active_doc_mut() {
                    if shift {
                        open.doc.outdent();
                    } else {
                        open.doc.indent();
                    }
                }
                self.ensure_cursor_visible();
            }
            "ISO_Left_Tab" | "BackTab" => {
                if let Some(open) = self.active_doc_mut() {
                    open.doc.outdent();
                }
                self.ensure_cursor_visible();
            }
            "Escape" => {
                if let Some(open) = self.active_doc_mut() {
                    let cursor = open.doc.cursor();
                    open.doc.set_cursor(cursor, false);
                    open.extra_cursors.clear();
                }
            }
            "space" => {
                self.multi_insert_text(" ");
                self.lsp_trigger_on_type_formatting(' ');
                self.ensure_cursor_visible();
            }
            _ => {
                if let Some(ch) = e.keystroke.key_char.as_deref() {
                    if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                        self.multi_insert_text(ch);
                        match ch.chars().last() {
                            Some('(') | Some(',') => {
                                let trigger = ch.chars().last();
                                self.lsp_trigger_signature_help(2, trigger, cx);
                            }
                            Some(')') => self.signature_help = None,
                            _ => {}
                        }
                        let mut chars = ch.chars();
                        if let (Some(single), None) = (chars.next(), chars.next()) {
                            self.lsp_trigger_on_type_formatting(single);
                        }
                        self.ensure_cursor_visible();
                    }
                }
            }
        }
        cx.notify();
    }

    fn explorer_key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = e.keystroke.key.as_str();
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
                self.workspace.selected = Some(rows[idx].path.clone());
            }
            "Down" => {
                let idx = match cur {
                    Some(i) => (i + 1).min(rows.len() - 1),
                    None => 0,
                };
                self.workspace.selected = Some(rows[idx].path.clone());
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
                    } else if let Some(parent) = rows[i].path.parent() {
                        self.workspace.selected = Some(parent.to_path_buf());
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
            "Return" | "KP_Enter" => {
                self.run_search(cx);
                let _ = window;
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    super::delete_word_backward(&mut self.search_query);
                } else {
                    self.search_query.pop();
                }
                changed = true;
            }
            "Delete" if mods.control => {
                super::delete_word_forward(&mut self.search_query);
                changed = true;
            }
            "space" => {
                if !mods.control && !mods.alt {
                    self.search_query.push(' ');
                    changed = true;
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            self.search_query.push_str(ch);
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            if self.search_query.trim().is_empty() {
                self.invalidate_search();
            } else {
                self.run_search(cx);
            }
        }
        cx.notify();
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
        if query.is_empty() {
            return Rc::new(Vec::new());
        }
        let Some(open) = self.docs.get_mut(idx) else {
            return Rc::new(Vec::new());
        };
        let version = open.doc.version;
        if let Some(cache) = &open.find_cache {
            if cache.version == version && cache.case_sensitive == case && cache.query == query {
                return cache.matches.clone();
            }
        }
        let matches = Rc::new(open.doc.find_all(&query, case, 2000));
        open.find_cache = Some(FindCache {
            version,
            query,
            case_sensitive: case,
            matches: matches.clone(),
        });
        matches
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
        let replacement = self.find.replace.clone();
        if let Some(open) = self.active_doc_mut() {
            open.doc.apply_edit(m.start, m.end, &replacement);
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

    /// Replace every match (each replacement is an undoable edit).
    pub(crate) fn replace_all(&mut self) {
        let matches = self.find_matches();
        if matches.is_empty() {
            self.status_message = Some("No results to replace".to_string());
            return;
        }
        let replacement = self.find.replace.clone();
        let count = matches.len();
        if let Some(open) = self.active_doc_mut() {
            for m in matches.iter().rev() {
                open.doc.apply_edit(m.start, m.end, &replacement);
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
        if self.split.is_some() && !self.settings_open && self.active_webview.is_none() {
            let mut col = div().class("editor-col");
            col = col.child(self.render_editor_groups(cx));
            if self.panel_visible {
                col = col.child(self.render_panel_resizer(cx));
                col = col.child(self.render_panel(window, cx));
            }
            return col;
        }
        let mut col = div().class("editor-col");
        col = col.child(self.render_tabs(cx));
        if self.settings_open {
            col = col.child(self.render_settings_view(cx));
            if self.panel_visible {
                col = col.child(self.render_panel_resizer(cx));
                col = col.child(self.render_panel(window, cx));
            }
            return col;
        }
        if let Some(panel_id) = self.active_webview.clone() {
            if self.ext_webviews.contains_key(&panel_id) {
                col = col.child(self.render_webview_panel(&panel_id, cx));
                if self.panel_visible {
                    col = col.child(self.render_panel_resizer(cx));
                    col = col.child(self.render_panel(window, cx));
                }
                return col;
            }
            self.active_webview = None;
        }
        if self.settings.breadcrumbs {
            col = col.child(self.render_breadcrumbs(cx));
        }
        if self.active.is_some() {
            col = col.child(self.render_viewport(cx));
        } else {
            col = col.child(self.render_welcome(cx));
        }
        if self.panel_visible {
            col = col.child(self.render_panel_resizer(cx));
            col = col.child(self.render_panel(window, cx));
        }
        col
    }

    fn render_editor_groups(&mut self, cx: &mut Context<Self>) -> Div {
        let Some(split) = self.split.clone() else {
            return div().class("editor-groups");
        };
        let left_focused = split.active_group == 0;
        let (left_idx, right_idx) = if left_focused {
            (self.active, split.secondary_active)
        } else {
            (split.primary_active, self.active)
        };
        let primary_tabs = split.primary_tabs.clone();
        let secondary_tabs = split.secondary_tabs.clone();
        let left_width = format!("width: {:.2}%; flex: none;", split.ratio * 100.0);
        let mut row = div().class("editor-groups");
        row = row.child(
            self.render_editor_group(0, left_idx, left_focused, &primary_tabs, cx)
                .style(left_width),
        );
        row = row.child(self.render_editor_split_resizer(cx));
        row = row.child(
            self.render_editor_group(1, right_idx, !left_focused, &secondary_tabs, cx)
                .style("flex: 1;"),
        );
        row
    }

    fn render_editor_split_resizer(&mut self, cx: &mut Context<Self>) -> Div {
        let dragging = self.resize_drag == Some(super::ResizeDrag::EditorSplit);
        let class = if dragging {
            "resizer resizer-v editor-split-resizer dragging"
        } else {
            "resizer resizer-v editor-split-resizer"
        };
        div()
            .id("editor-split-resizer")
            .class(class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.resize_drag = Some(super::ResizeDrag::EditorSplit);
                    cx.notify();
                }),
            )
            .on_double_click(cx.listener(|this, _, _, cx| {
                if let Some(split) = this.split.as_mut() {
                    split.ratio = 0.5;
                }
                cx.notify();
            }))
    }

    fn render_editor_group(
        &mut self,
        group: usize,
        idx: Option<usize>,
        focused: bool,
        tabs: &[usize],
        cx: &mut Context<Self>,
    ) -> Div {
        let class = match (focused, group == 1) {
            (true, true) => "editor-group focused split-right",
            (true, false) => "editor-group focused",
            (false, true) => "editor-group split-right",
            (false, false) => "editor-group",
        };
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
        pane = pane.child(self.render_group_tabs(group, tabs, idx, cx));
        if self.settings.breadcrumbs {
            pane = pane.child(self.render_breadcrumbs_for(idx, cx));
        }
        if let Some(i) = idx {
            pane = pane.child(self.render_viewport_idx(i, group, focused, cx));
        } else {
            pane = pane.child(self.render_welcome(cx));
        }
        pane
    }

    fn render_group_tabs(
        &mut self,
        group: usize,
        tabs: &[usize],
        active_idx: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut bar = div().class("tabs-bar");
        for &i in tabs {
            if i >= self.docs.len() {
                continue;
            }
            let active = active_idx == Some(i);
            let name = self.doc_display_name(i);
            let dirty = self.docs[i].doc.dirty;
            let lang = self.docs[i].doc.language;
            let doc_path = self.docs[i].doc.path.clone();
            let icon = self.file_icon_for(lang, doc_path.as_deref(), &name);
            let class = if active { "tab active" } else { "tab" };
            let mut tab = div()
                .id(format!("tab-{group}-{i}"))
                .class(class)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.focus_editor_group(group);
                        this.activate_doc(i);
                        cx.notify();
                    }),
                )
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
                    .child(
                        img()
                            .src("assets/icons/close.svg")
                            .w(px(11.0))
                            .h(px(11.0)),
                    ),
            );
            bar = bar.child(tab);
        }
        bar = bar.child(div().class("tabs-spacer"));
        bar.child(self.render_tab_actions(group, cx))
    }

    fn render_tab_actions(&mut self, group: usize, cx: &mut Context<Self>) -> Div {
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
            .child(
                img()
                    .src("assets/icons/split.svg")
                    .w(px(16.0))
                    .h(px(16.0)),
            );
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
                    this.editor_tab_menu = Some((group, pos.0, pos.1));
                    cx.notify();
                }),
            )
            .child("…");
        div()
            .class("tabs-actions")
            .child(split_btn)
            .child(more_btn)
    }

    pub(crate) fn render_editor_tab_menu_layer(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let (_group, x, y) = self.editor_tab_menu?;
        let entries: [(&str, &str, &str, &str); 5] = [
            ("editor-tab-menu-split", "Split Editor Right", "Ctrl+\\", "view.split_editor"),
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
                    this.execute_command(cmd, window, cx);
                }))
                .child(span().child(label.to_string()));
            if !key.is_empty() {
                row = row.child(span().class("mkey").child(key.to_string()));
            }
            dropdown = dropdown.child(row);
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
                this.panel_h = super::PANEL_H;
                this.schedule_session_save();
                cx.notify();
            }))
    }

    fn render_tabs(&mut self, cx: &mut Context<Self>) -> Div {
        let mut bar = div().class("tabs-bar");
        let settings_open = self.settings_open;
        let webview_active = self.active_webview.is_some();
        for i in 0..self.docs.len() {
            let active = !settings_open && !webview_active && self.active == Some(i);
            let name = self.doc_display_name(i);
            let dirty = self.docs[i].doc.dirty;
            let lang = self.docs[i].doc.language;
            let doc_path = self.docs[i].doc.path.clone();
            let icon = self.file_icon_for(lang, doc_path.as_deref(), &name);
            let class = if active { "tab active" } else { "tab" };
            let mut tab = div()
                .id(format!("tab-{i}"))
                .class(class)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        this.settings_open = false;
                        this.active_webview = None;
                        this.activate_doc(i);
                        cx.notify();
                    }),
                )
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
                    .child(
                        img()
                            .src("assets/icons/close.svg")
                            .w(px(11.0))
                            .h(px(11.0)),
                    ),
            );
            bar = bar.child(tab);
        }
        if settings_open {
            let class = if settings_open { "tab active" } else { "tab" };
            bar = bar.child(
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
                    .child(div().class("icon").child(img().src("assets/icons/settings.svg")))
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
                            .child(
                                img()
                                    .src("assets/icons/close.svg")
                                    .w(px(11.0))
                                    .h(px(11.0)),
                            ),
                    ),
            );
        }
        let webviews: Vec<(String, String)> = self
            .ext_webviews
            .values()
            .map(|panel| (panel.id.clone(), panel.title.clone()))
            .collect();
        for (panel_id, title) in webviews {
            let active = !settings_open && self.active_webview.as_deref() == Some(panel_id.as_str());
            let class = if active { "tab active" } else { "tab" };
            let pid_click = panel_id.clone();
            let pid_close = panel_id.clone();
            bar = bar.child(
                div()
                    .id(format!("tab-webview-{panel_id}"))
                    .class(class)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.settings_open = false;
                            this.active_webview = Some(pid_click.clone());
                            this.focus = FocusArea::Editor;
                            cx.notify();
                        }),
                    )
                    .child(div().class("tab-top"))
                    .child(
                        div()
                            .class("icon")
                            .child(img().src("assets/icons/webview.svg")),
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
                            .child(
                                img()
                                    .src("assets/icons/close.svg")
                                    .w(px(11.0))
                                    .h(px(11.0)),
                            ),
                    ),
            );
        }
        bar = bar.child(div().class("tabs-spacer"));
        bar.child(self.render_tab_actions(0, cx))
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
        self.render_breadcrumbs_for(idx, cx)
    }

    fn render_breadcrumbs_for(&mut self, doc_idx: Option<usize>, _cx: &mut Context<Self>) -> Div {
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
            crumbs = crumbs
                .child(span().class("crumb-sep").child("›"))
                .child(
                    div()
                        .id("breadcrumb-symbol")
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
        let line_numbers = self.settings.line_numbers;

        let find_open = self.find.open;
        let find_focus = self.focus == FocusArea::Find;
        let find_query = self.find.query.clone();
        let find_case = self.find.case_sensitive;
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
        let inlay_hints = std::mem::take(&mut self.docs[idx].inlay_hints);
        let color_infos = std::mem::take(&mut self.docs[idx].color_infos);
        let doc_highlights = std::mem::take(&mut self.docs[idx].doc_highlights);
        let doc_links = std::mem::take(&mut self.docs[idx].doc_links);
        let code_lenses = std::mem::take(&mut self.docs[idx].code_lenses);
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

        // Find matches for the visible lines and the widget's counter.
        let mut find_by_line: HashMap<usize, Vec<(usize, usize, bool)>> = HashMap::new();
        let mut find_count = 0usize;
        let mut find_current = 0usize;
        if find_open && !find_query.is_empty() {
            let matches = self.find_matches_for(idx);
            find_count = matches.len();
            if find_count > 0 {
                find_current = find_index.min(find_count - 1);
                for (mi, m) in matches.iter().enumerate() {
                    if m.start.line >= first_line && m.start.line <= last_line {
                        find_by_line.entry(m.start.line).or_default().push((
                            m.start.col,
                            m.end.col,
                            mi == find_current,
                        ));
                    }
                }
            }
        }

        let sel_range = selection.range();
        let text_left = gutter_w + TEXT_PAD - scroll_x;
        let current_row = if let Some(w) = &wrap {
            w.row_of_position(cursor.line, cursor.col)
                .map(|(r, _)| r)
                .unwrap_or(cursor.line)
        } else {
            cursor.line
        };
        let cursor_disp = rows
            .get(current_row.saturating_sub(first_row))
            .filter(|rv| rv.row == current_row)
            .map(|rv| segment_disp(rv, cursor.col))
            .unwrap_or_else(|| display_col(&self.docs[idx].doc.line(cursor.line), cursor.col));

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

        // selection and find highlight rectangles (under the text)
        let mut rects: Vec<Div> = Vec::new();
        for rv in &rows {
            let y = rv.row as f32 * LINE_H - scroll_y;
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
                        let d0 = segment_disp(rv, sc);
                        let d1 = segment_disp(rv, ec);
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
            if let Some(hits) = find_by_line.get(&rv.line) {
                for (sc0, ec0, is_current) in hits {
                    if *ec0 <= rv.start_col || *sc0 >= rv.end_col {
                        continue;
                    }
                    let sc = (*sc0).max(rv.start_col);
                    let ec = (*ec0).min(rv.end_col);
                    let d0 = segment_disp(rv, sc);
                    let d1 = segment_disp(rv, ec).max(d0 + 1);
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
        // Provider document highlights (background fills under the text) and
        // document-link underlines. Wrapped rows intersect the range the same
        // way selection and find rects do.
        let mut highlight_seen: HashMap<usize, usize> = HashMap::new();
        let mut link_seen: HashMap<usize, usize> = HashMap::new();
        for rv in &rows {
            let y = rv.row as f32 * LINE_H - scroll_y;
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
                let d0 = segment_disp(rv, sc);
                let d1 = segment_disp(rv, ec).max(d0 + 1);
                let x = gutter_w + TEXT_PAD + d0 as f32 * char_w - scroll_x;
                let w = (d1 - d0) as f32 * char_w;
                let seen = highlight_seen.entry(hi).or_insert(0);
                let id = if *seen == 0 {
                    format!("doc-highlight-{hi}")
                } else {
                    format!("doc-highlight-{hi}-{}", rv.row)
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
                let d0 = segment_disp(rv, sc);
                let d1 = segment_disp(rv, ec).max(d0 + 1);
                let x = gutter_w + TEXT_PAD + d0 as f32 * char_w - scroll_x;
                let w = (d1 - d0) as f32 * char_w;
                let seen = link_seen.entry(li).or_insert(0);
                let id = if *seen == 0 {
                    format!("doc-link-{li}")
                } else {
                    format!("doc-link-{li}-{}", rv.row)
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
        let diag_list = self
            .docs[idx]
            .doc
            .path
            .clone()
            .map(|p| self.diagnostics_for(&p))
            .unwrap_or_default();
        for diag in &diag_list {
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
                let d0 = segment_disp(rv, sc);
                let d1 = if is_point {
                    d0 + 1
                } else {
                    segment_disp(rv, ec).max(d0 + 1)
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
        if let Some((open_pos, close_pos)) = self.docs[idx].matching_bracket_cached() {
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
                let dcol = segment_disp(rv, col);
                let x = gutter_w + TEXT_PAD + dcol as f32 * char_w - scroll_x;
                let y = row_idx as f32 * LINE_H - scroll_y;
                rects.push(
                    div()
                        .id(format!("bracket-match-{bi}"))
                        .class("bracket-match")
                        .left(px(x))
                        .top(px(y))
                        .w(px(char_w))
                        .h(px(LINE_H - 2.0)),
                );
            }
        }
        layers.extend(rects);

        // Group inlay hints by line/char column; hints render inline between
        // text runs at their anchor position.
        let mut hints_by_line: HashMap<usize, Vec<(usize, String)>> = HashMap::new();
        for hint in &inlay_hints {
            let line = hint.position.line as usize;
            let mut display = String::new();
            if hint.padding_left {
                display.push(' ');
            }
            display.push_str(&hint.label);
            if hint.padding_right {
                display.push(' ');
            }
            if display.is_empty() {
                continue;
            }
            for rv in &rows {
                if rv.line != line {
                    continue;
                }
                let col = char_col_from_utf16(&rv.text, hint.position.character).min(rv.line_len);
                let in_segment = (col >= rv.start_col && col < rv.end_col)
                    || (col == rv.end_col && rv.end_col == rv.line_len);
                if in_segment {
                    hints_by_line
                        .entry(rv.line)
                        .or_default()
                        .push((col, display.clone()));
                    break;
                }
            }
        }
        for hints in hints_by_line.values_mut() {
            hints.sort_by_key(|(col, _)| *col);
        }

        // visible rows: tokens become colored spans
        let mut line_els: Vec<Div> = Vec::new();
        let mut numbers: Vec<Div> = Vec::new();
        for rv in &rows {
            let y = rv.row as f32 * LINE_H - scroll_y;
            let tokens = self.docs[idx].doc.highlight_line_ref(rv.line);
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

            // Merge adjacent runs with the same style. Punctuation/operators
            // inherit the line color, so they become bare text children instead
            // of styled BUI elements; this cuts each highlighted line from ~13
            // elements to ~5 spans plus text runs.
            let mut text_runs: Vec<(usize, usize, Option<SpanStyle>)> = Vec::new();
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
                    text_runs.push((run_start, run_end, run_style));
                    run_start = run_end;
                    run_end = te;
                    run_style = Some(style);
                }
            }
            if let Some(style) = run_style {
                // Include any trailing whitespace in the last token's run.
                run_end = end_byte.max(run_end);
                text_runs.push((run_start, run_end, Some(style)));
            } else if start_byte < end_byte {
                text_runs.push((start_byte, end_byte, None));
            }

            let mut row_hints: Vec<(usize, &str)> = hints_by_line
                .get(&rv.line)
                .map(|hints| {
                    hints
                        .iter()
                        .filter_map(|(col, text)| {
                            if *col < rv.start_col || *col > rv.end_col {
                                return None;
                            }
                            if *col == rv.end_col && rv.end_col != rv.line_len {
                                return None;
                            }
                            let byte = if *col >= rv.line_len {
                                rv.text.len()
                            } else {
                                byte_of_col(&rv.text, *col)
                            };
                            if byte < start_byte || byte > end_byte {
                                return None;
                            }
                            Some((byte, text.as_str()))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            row_hints.sort_by_key(|(byte, _)| *byte);
            let mut hint_idx = 0usize;
            let mut spans: Vec<AnyElement> = Vec::new();
            let mut disp = 0usize;
            for (mut rs, re, style) in text_runs {
                while hint_idx < row_hints.len() && row_hints[hint_idx].0 <= re {
                    let hb = row_hints[hint_idx].0;
                    let split = hb.max(rs);
                    if split > rs {
                        push_styled_text(&mut spans, &mut disp, &rv.text[rs..split], style);
                        rs = split;
                    }
                    while hint_idx < row_hints.len() && row_hints[hint_idx].0 == hb {
                        let hint_text = row_hints[hint_idx].1;
                        disp += display_col(hint_text, hint_text.chars().count());
                        spans.push(
                            span()
                                .id(format!("inlay-hint-{}-{}", rv.row, hint_idx))
                                .class("inlay-hint")
                                .child(hint_text.to_string())
                                .into_any_element(),
                        );
                        hint_idx += 1;
                    }
                    if hb == re {
                        break;
                    }
                }
                if rs < re {
                    push_styled_text(&mut spans, &mut disp, &rv.text[rs..re], style);
                }
            }

            // Row ids are only needed for wrap/fold tests and debugging;
            // skipping them on the unwrapped fast path keeps per-frame BUI
            // element bookkeeping minimal for large files.
            let mut line_el = if wrap.is_some() {
                div()
                    .id(format!("code-row-{}", rv.row))
                    .class("code-line code")
                    .top(px(y))
                    .left(px(text_left))
            } else {
                div()
                    .class("code-line code")
                    .top(px(y))
                    .left(px(text_left))
            };
            line_el = line_el.children(spans);
            if rv.folded {
                line_el = line_el.child(span().class("fold-ellipsis").child("…"));
            }
            line_els.push(line_el);

            if rv.first_seg && rv.foldable {
                numbers.push(
                    div()
                        .id(format!("fold-toggle-{}", rv.line))
                        .class(format!(
                            "fold-chevron{}",
                            if rv.folded { " collapsed" } else { "" }
                        ))
                        .top(px(y))
                        .child(if rv.folded { "▸" } else { "▾" }),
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
                    .child("▶");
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
            layers.push(
                div()
                    .id(format!("color-swatch-{ci}"))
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

        // code lenses: clickable labels right-aligned on visible rows, clear
        // of the minimap and the line text.
        if !code_lenses.is_empty() {
            let right_margin = if self.settings.minimap { 94.0 } else { 24.0 };
            let right_edge = (vp_w - right_margin).max(gutter_w + TEXT_PAD + 24.0);
            let mut per_line_counts: HashMap<usize, usize> = HashMap::new();
            let mut line_cursor: HashMap<usize, f32> = HashMap::new();
            let mut lens_els: Vec<Div> = Vec::new();
            for lens in &code_lenses {
                let Some(cmd) = lens.command.as_ref() else {
                    continue;
                };
                let line = lens.range.start.line as usize;
                let Some(rv) = rows.iter().find(|rv| rv.line == line && rv.first_seg) else {
                    continue;
                };
                let lens_idx = *per_line_counts.entry(line).or_insert(0);
                per_line_counts.insert(line, lens_idx + 1);
                let title = cmd.title.clone();
                let lens_w = (title.chars().count() as f32 * char_w + 16.0)
                    .max(28.0)
                    .min((right_edge - gutter_w - TEXT_PAD).max(28.0));
                let right = line_cursor.get(&line).copied().unwrap_or(right_edge);
                let x = (right - lens_w).max(gutter_w + TEXT_PAD);
                line_cursor.insert(line, (x - 8.0).max(gutter_w + TEXT_PAD));
                let y = rv.row as f32 * LINE_H - scroll_y;
                let command = cmd.command.clone();
                let arguments = cmd.arguments.clone();
                lens_els.push(
                    div()
                        .id(format!("code-lens-{line}-{lens_idx}"))
                        .class("code-lens")
                        .left(px(x))
                        .top(px(y))
                        .w(px(lens_w))
                        .h(px(LINE_H))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.focus = FocusArea::Editor;
                                if command.is_empty() {
                                    let msg = "Code lens has no command".to_string();
                                    this.status_message = Some(msg.clone());
                                    this.push_output(msg);
                                } else {
                                    this.run_extension_command_with_args(
                                        &command,
                                        arguments.clone(),
                                        cx,
                                    );
                                }
                                cx.notify();
                            }),
                        )
                        .child(span().class("code-lens-title").child(title)),
                );
            }
            layers.extend(lens_els);
        }

        // cursor
        if show_cursor && current_row >= first_row && current_row <= last_row {
            let y = current_row as f32 * LINE_H - scroll_y;
            let x = gutter_w + TEXT_PAD + cursor_disp as f32 * char_w - scroll_x;
            layers.push(
                div()
                    .class("cursor")
                    .left(px(x))
                    .top(px(y))
                    .h(px(LINE_H - 2.0))
                    .w(px(2.0)),
            );
        }

        // extra cursors (multi-cursor)
        for pos in self.docs[idx].extra_cursors.clone() {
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
            let dcol = segment_disp(rv, pos.col);
            let x = gutter_w + TEXT_PAD + dcol as f32 * char_w - scroll_x;
            let y = row_idx as f32 * LINE_H - scroll_y;
            layers.push(
                div()
                    .class("cursor cursor-extra")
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
                    this.refresh_active_wrap();
                    let rel_y = e.position.y.0 - this.geom.vp_y;
                    let scroll_y = this.docs.get(idx).map(|o| o.scroll_y).unwrap_or(0.0);
                    let row_count = this.docs[idx].wrap.as_ref().map(|w| w.row_count()).unwrap_or_else(|| this.docs[idx].doc.line_count()).max(1);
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
                }),
            );
        for n in numbers {
            gutter = gutter.child(n);
        }

        // vertical scrollbar
        let content_h = row_count as f32 * LINE_H + 8.0;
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
                let content_h = this.active_row_count() as f32 * LINE_H + 8.0;
                let max_y = (content_h - this.geom.vp_h).max(0.0);
                if let Some(open) = this.active_doc_mut() {
                    open.scroll_y = frac * max_y;
                }
                this.focus = FocusArea::Editor;
                cx.stop_propagation();
                cx.notify();
            }),
        );
        if content_h > vp_h {
            let thumb_h = (vp_h * vp_h / content_h).max(24.0);
            let travel = (vp_h - thumb_h).max(0.0);
            let max_y = (content_h - vp_h).max(1.0);
            let frac = (scroll_y / max_y).clamp(0.0, 1.0);
            let thumb_top = frac * travel;
            scrollbar = scrollbar.child(
                div()
                    .class("scrollbar-thumb")
                    .top(px(thumb_top))
                    .h(px(thumb_h)),
            );
        }

        let mut viewport = div()
            .id("editor-viewport")
            .class("editor-viewport")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    if this.split.is_some() {
                        this.focus_editor_group(group);
                    }
                    this.focus = FocusArea::Editor;
                    this.completion = None;
                    this.hover = None;
                    this.signature_help = None;
                    if let Some(pos) = this.position_from_point(e.position.x.0, e.position.y.0) {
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
                            open.extra_cursors.clear();
                            if e.click_count >= 2 {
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
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                if e.pressed_button != Some(MouseButton::Left) {
                    if this.dragging {
                        this.dragging = false;
                        cx.notify();
                    }
                    return;
                }
                if !this.dragging {
                    return;
                }
                if let Some(pos) = this.position_from_point(e.position.x.0, e.position.y.0) {
                    if let Some(open) = this.active_doc_mut() {
                        let anchor = open.doc.selection.anchor;
                        open.doc.set_selection(anchor, pos);
                    }
                    this.ensure_cursor_visible();
                    cx.notify();
                }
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
                });
                cx.notify();
            }))
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, cx| {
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
                    .id(if group == 0 { "charprobe" } else { "charprobe-1" })
                    .class("code probe")
                    .child("0000000000"),
            )
            .child(gutter)
            .child(scrollbar);
        for layer in layers {
            viewport = viewport.child(layer);
        }
        // Put the wrap layout back after the frame's layer building.
        self.docs[idx].wrap = wrap;
        self.docs[idx].inlay_hints = inlay_hints;
        self.docs[idx].color_infos = color_infos;
        self.docs[idx].doc_highlights = doc_highlights;
        self.docs[idx].doc_links = doc_links;
        self.docs[idx].code_lenses = code_lenses;
        if self.settings.minimap {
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
                                .class(case_class)
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.find.case_sensitive = !this.find.case_sensitive;
                                        this.find.index = 0;
                                        this.jump_to_find(0);
                                        cx.notify();
                                    }),
                                )
                                .child("Aa"),
                        )
                        .child(
                            div()
                                .class("find-btn")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.find_step(-1);
                                        cx.notify();
                                    }),
                                )
                                .child(
                                    img()
                                        .src("assets/icons/chevron-right.svg")
                                        .w(px(12.0))
                                        .h(px(12.0))
                                        .css("transform", "rotate(-90deg)"),
                                ),
                        )
                        .child(
                            div()
                                .class("find-btn")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.find_step(1);
                                        cx.notify();
                                    }),
                                )
                                .child(
                                    img()
                                        .src("assets/icons/chevron-right.svg")
                                        .w(px(12.0))
                                        .h(px(12.0))
                                        .css("transform", "rotate(90deg)"),
                                ),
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
                                .child(
                                    img()
                                        .src("assets/icons/close.svg")
                                        .w(px(12.0))
                                        .h(px(12.0)),
                                ),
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
                                        this.replace_current();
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
                                        this.replace_all();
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
            if let Some(popup) = self.render_signature_popup(cx) {
                viewport = viewport.child(popup);
            }
            if let Some(popup) = self.render_completion_popup(cx) {
                viewport = viewport.child(popup);
            }
            if let Some(popup) = self.render_hover_popup(cx) {
                viewport = viewport.child(popup);
            }
        }

        viewport
    }

    fn render_minimap(&mut self, idx: usize, group: usize, cx: &mut Context<Self>) -> Div {
        let rows = ((self.geom.vp_h / 3.0).floor() as usize).max(1);
        let version = self.docs[idx].doc.version;
        let cached = self.docs[idx]
            .minimap
            .as_ref()
            .is_some_and(|c| c.version == version && c.rows == rows);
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
                    minimap_line_bars(&text, lang, r, &mut bars);
                }
            }
            let bars = Rc::new(bars);
            self.docs[idx].minimap = Some(super::MinimapCache {
                version,
                rows,
                bars: bars.clone(),
            });
            bars
        };
        let colors = minimap_colors(&self.active_color_theme);
        let scroll_y = self.docs[idx].scroll_y;
        let vp_h = self.geom.vp_h.max(1.0);
        let row_count = self.docs[idx].doc.line_count().max(1);
        let content_h = row_count as f32 * LINE_H;
        let slider_top = (scroll_y / content_h.max(1.0)).clamp(0.0, 1.0) * vp_h;
        let slider_h = (vp_h / content_h.max(1.0) * vp_h).clamp(18.0, vp_h);
        let minimap_id = if group == 0 { "minimap" } else { "minimap-1" };
        let mut minimap = div()
            .id(minimap_id)
            .class("minimap")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    if this.split.is_some() {
                        this.focus_editor_group(group);
                    }
                    let rel_y = (e.position.y.0 - this.geom.vp_y).clamp(0.0, this.geom.vp_h.max(1.0));
                    let frac = rel_y / this.geom.vp_h.max(1.0);
                    this.refresh_active_wrap();
                    let line_count = this.docs.get(idx).map(|o| o.doc.line_count()).unwrap_or(0);
                    let line = ((frac * line_count as f32).floor() as usize)
                        .min(line_count.saturating_sub(1));
                    let row = this
                        .docs
                        .get(idx)
                        .and_then(|o| o.wrap.as_ref().map(|w| w.row_for_line_start(line)))
                        .unwrap_or(line);
                    if let Some(open) = this.docs.get_mut(idx) {
                        open.scroll_y = row as f32 * LINE_H;
                    }
                    this.clamp_scroll();
                    this.focus = FocusArea::Editor;
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            // Paint every bar on one canvas instead of building hundreds of
            // absolutely-positioned divs every frame.
            .child(canvas(move |bounds, painter| {
                let x = bounds.origin.x + 2.0;
                let oy = bounds.origin.y;
                let max_x = bounds.origin.x + bounds.size.width - 2.0;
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
            }).class("minimap-canvas"))
            .child(
                div()
                    .id("minimap-slider")
                    .class("minimap-slider")
                    .top(px(slider_top))
                    .h(px(slider_h)),
            );
        let _ = &mut minimap;
        minimap
    }
}
