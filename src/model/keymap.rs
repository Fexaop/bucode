//! Keybindings: default shortcuts from the command table plus a VS Code-style
//! `keybindings.json` overlay.
//!
//! Format: `[{ "key": "ctrl+shift+p", "command": "view.command_palette",
//! "when": "editorTextFocus" }]`. `key` can be a chord sequence separated by
//! spaces ("ctrl+k ctrl+s"). A command prefixed with `-` removes a default.
//! `when` supports `&&`-separated context keys and `!` negation.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use serde::Deserialize;
use serde_json::{Map, Value};

use super::commands::{CommandGroup, COMMANDS};
use super::settings::parse_jsonc;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    /// Normalized key name: lowercase letters, "escape", "return", "space",
    /// "up", "f1", "/" ...
    pub key: String,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

fn is_valid_key_token(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    match lower.as_str() {
        "escape" | "esc" | "enter" | "return" | "kp_enter" | "backspace"
        | "back_space" | "delete" | "del" | "tab" | "backtab" | "iso_left_tab"
        | "space" | "spacebar" | "up" | "arrowup" | "down" | "arrowdown" | "left"
        | "arrowleft" | "right" | "arrowright" | "home" | "end" | "pageup"
        | "prior" | "pagedown" | "next" | "insert" | "ins" | "grave" | "backquote"
        | "minus" | "equal" | "plus" | "bracketleft" | "bracketright"
        | "backslash" | "semicolon" | "quote" | "comma" | "period" | "slash"
        | "printscreen" => true,
        _ => {
            if let Some(num) = lower.strip_prefix('f') {
                if let Ok(n) = num.parse::<u8>() {
                    return (1..=35).contains(&n);
                }
            }
            let mut chars = raw.chars();
            matches!((chars.next(), chars.next()), (Some(_), None))
        }
    }
}

impl Chord {
    pub fn parse(text: &str) -> Option<Chord> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        // A literal "+" key is written as "+" alone or with a trailing "++"
        // (for example "ctrl++"). It is not an empty modifier token.
        let (body, plus_key) = if trimmed == "+" {
            ("", true)
        } else if let Some(prefix) = trimmed.strip_suffix("++") {
            (prefix, true)
        } else {
            (trimmed, false)
        };
        let (mut ctrl, mut shift, mut alt) = (false, false, false);
        let mut key: Option<String> = None;
        if !body.is_empty() {
            for part in body.split('+') {
                let part = part.trim();
                if part.is_empty() {
                    return None;
                }
                match part.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => {
                        if key.is_some() {
                            return None;
                        }
                        ctrl = true;
                    }
                    "shift" => {
                        if key.is_some() {
                            return None;
                        }
                        shift = true;
                    }
                    "alt" | "option" => {
                        if key.is_some() {
                            return None;
                        }
                        alt = true;
                    }
                    "cmd" | "meta" | "super" | "win" => {
                        if key.is_some() {
                            return None;
                        }
                        alt = true; // no Super distinction yet
                    }
                    _ => {
                        if key.is_some() || !is_valid_key_token(part) {
                            return None;
                        }
                        key = Some(normalize_key(part));
                    }
                }
            }
        }
        if plus_key {
            if key.is_some() {
                return None;
            }
            key = Some("+".to_string());
        }
        let key = key?;
        Some(Chord {
            key,
            ctrl,
            shift,
            alt,
        })
    }

    pub fn display(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".into());
        }
        if self.shift {
            parts.push("Shift".into());
        }
        if self.alt {
            parts.push("Alt".into());
        }
        parts.push(display_key(&self.key));
        parts.join("+")
    }
}

pub fn normalize_key(raw: &str) -> String {
    match raw.to_ascii_lowercase().as_str() {
        "escape" | "esc" => "escape".into(),
        "enter" | "return" | "kp_enter" => "return".into(),
        "backspace" | "back_space" => "backspace".into(),
        "delete" | "del" => "delete".into(),
        "tab" | "backtab" | "iso_left_tab" => "tab".into(),
        "space" | "spacebar" => "space".into(),
        "up" | "arrowup" => "up".into(),
        "down" | "arrowdown" => "down".into(),
        "left" | "arrowleft" => "left".into(),
        "right" | "arrowright" => "right".into(),
        "home" => "home".into(),
        "end" => "end".into(),
        "pageup" | "prior" => "pageup".into(),
        "pagedown" | "next" => "pagedown".into(),
        "`" | "grave" | "backquote" => "`".into(),
        "-" | "minus" => "-".into(),
        "=" | "equal" | "plus" => "=".into(),
        "[" | "bracketleft" => "[".into(),
        "]" | "bracketright" => "]".into(),
        "\\" | "backslash" => "\\".into(),
        ";" | "semicolon" => ";".into(),
        "'" | "quote" => "'".into(),
        "," | "comma" => ",".into(),
        "." | "period" => ".".into(),
        "/" | "slash" => "/".into(),
        other => other.to_string(),
    }
}

fn display_key(key: &str) -> String {
    match key {
        "escape" => "Esc".into(),
        "return" => "Enter".into(),
        "backspace" => "Backspace".into(),
        "delete" => "Delete".into(),
        "tab" => "Tab".into(),
        "space" => "Space".into(),
        "up" => "Up".into(),
        "down" => "Down".into(),
        "left" => "Left".into(),
        "right" => "Right".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "pageup" => "PageUp".into(),
        "pagedown" => "PageDown".into(),
        other if other.len() == 1 => other.to_ascii_uppercase(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        }
    }
}

/// Debug session state exposed through the `debugState` context key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DebugContextState {
    #[default]
    Inactive,
    Initializing,
    Running,
    Stopped,
}

impl DebugContextState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inactive => "inactive",
            Self::Initializing => "initializing",
            Self::Running => "running",
            Self::Stopped => "stopped",
        }
    }
}

/// Key state used by `when` clauses.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeyContext {
    pub editor_text_focus: bool,
    pub editor_focus: bool,
    pub find_input_focus: bool,
    pub find_widget_visible: bool,
    pub search_focus: bool,
    pub search_input_focus: bool,
    pub replace_input_focus: bool,
    pub explorer_focus: bool,
    pub explorer_viewlet_visible: bool,
    pub search_viewlet_visible: bool,
    pub sidebar_focus: bool,
    pub side_bar_visible: bool,
    pub activity_bar_visible: bool,
    pub status_bar_visible: bool,
    pub panel_visible: bool,
    pub palette_focus: bool,
    pub terminal_focus: bool,
    pub terminal_is_open: bool,
    pub terminal_process_supported: bool,
    pub panel_focus: bool,
    pub input_focus: bool,
    pub text_input_focus: bool,
    pub quick_input_visible: bool,
    pub quick_pick_visible: bool,
    pub input_box_visible: bool,
    pub confirm_dialog_visible: bool,
    pub suggest_widget_visible: bool,
    pub parameter_hints_visible: bool,
    pub rename_input_visible: bool,
    pub replace_active: bool,
    pub has_selection: bool,
    pub has_multiple_selections: bool,
    pub editor_is_open: bool,
    pub resource_is_untitled: bool,
    pub resource_is_dirty: bool,
    pub active_editor_group_empty: bool,
    pub readonly: bool,
    pub can_navigate_back: bool,
    pub can_navigate_forward: bool,
    pub can_toggle_word_wrap: bool,
    pub editor_word_wrap: bool,
    pub panel_maximized: bool,
    pub in_zen_mode: bool,
    pub in_debug_mode: bool,
    pub debug_state: DebugContextState,
    pub debug_type: Option<String>,
    pub debug_paused: bool,
    pub debug_console_focus: bool,
    pub diff_editor_focus: bool,
    pub merge_editor_focus: bool,
    /// ID of the view currently focused (sidebar/panel view or contributed
    /// extension view). `None` when focus is outside any view.
    pub focused_view: Option<String>,
    /// Editor pane id of the active editor (`activeEditor` context key).
    pub active_editor: Option<&'static str>,
    /// Comma-separated editor view types usable for the active file
    /// (`activeEditorAvailableEditorIds` context key). Empty when no file is
    /// active or the active editor cannot switch view types.
    pub active_editor_available_editor_ids: String,
    /// Opened workspace kind (`empty` or `folder`) for `workbenchState`.
    pub workbench_state: &'static str,
    pub resource_language: String,
    pub resource_scheme: String,
    pub resource_filename: String,
    pub resource_extname: String,
    pub resource_dirname: String,
    pub resource_path: String,
    /// Dynamically set context keys (`setContext` / `vscode.commands.executeCommand`).
    pub extra: HashMap<String, serde_json::Value>,
}

#[derive(Clone, Debug)]
enum WhenValue {
    Bool(bool),
    Str(String),
    Num(f64),
    Json(serde_json::Value),
}

impl WhenValue {
    fn from_json(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Bool(b) => WhenValue::Bool(*b),
            serde_json::Value::String(s) => WhenValue::Str(s.clone()),
            serde_json::Value::Number(n) => n
                .as_f64()
                .map(WhenValue::Num)
                .unwrap_or(WhenValue::Bool(false)),
            serde_json::Value::Null => WhenValue::Bool(false),
            other => WhenValue::Json(other.clone()),
        }
    }

    fn truthy(&self) -> bool {
        match self {
            WhenValue::Bool(b) => *b,
            WhenValue::Str(s) => !s.is_empty() && s != "false",
            WhenValue::Num(n) => *n != 0.0 && !n.is_nan(),
            WhenValue::Json(serde_json::Value::Array(items)) => !items.is_empty(),
            WhenValue::Json(serde_json::Value::Object(map)) => !map.is_empty(),
            WhenValue::Json(serde_json::Value::Null) => false,
            WhenValue::Json(serde_json::Value::Bool(b)) => *b,
            WhenValue::Json(serde_json::Value::String(s)) => !s.is_empty() && s != "false",
            WhenValue::Json(serde_json::Value::Number(n)) => {
                n.as_f64().map(|n| n != 0.0).unwrap_or(false)
            }
        }
    }

    fn as_string(&self) -> String {
        match self {
            WhenValue::Bool(b) => b.to_string(),
            WhenValue::Str(s) => s.clone(),
            WhenValue::Num(n) => {
                if n.fract() == 0.0 {
                    format!("{}", *n as i64)
                } else {
                    n.to_string()
                }
            }
            WhenValue::Json(value) => json_when_string(value),
        }
    }

}

fn json_when_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(map) => {
            if let Some(path) = map
                .get("fsPath")
                .and_then(serde_json::Value::as_str)
                .or_else(|| map.get("path").and_then(serde_json::Value::as_str))
            {
                if let Some(scheme) = map.get("scheme").and_then(serde_json::Value::as_str) {
                    if scheme == "file" {
                        return format!("file://{path}");
                    }
                    return format!("{scheme}://{path}");
                }
                return path.to_string();
            }
            value.to_string()
        }
        other => other.to_string(),
    }
}

fn when_path_token(value: &str) -> &str {
    value
        .strip_prefix("file://")
        .unwrap_or(value)
        .trim_start_matches('/')
}

fn when_values_match(left: &str, right: &str) -> bool {
    left == right || when_path_token(left) == when_path_token(right)
}

fn json_item_matches(left: &WhenValue, item: &serde_json::Value) -> bool {
    let left_string = left.as_string();
    match item {
        serde_json::Value::Array(items) => items
            .iter()
            .any(|entry| json_item_matches(left, entry)),
        serde_json::Value::Object(map) => {
            if let Some(path) = map
                .get("fsPath")
                .and_then(serde_json::Value::as_str)
                .or_else(|| map.get("path").and_then(serde_json::Value::as_str))
            {
                if when_values_match(&left_string, path) {
                    return true;
                }
                let uri = json_when_string(item);
                if when_values_match(&left_string, &uri) {
                    return true;
                }
            }
            map.values().any(|entry| json_item_matches(left, entry))
        }
        serde_json::Value::String(text) => when_values_match(&left_string, text),
        other => when_values_match(&left_string, &other.to_string()),
    }
}

fn value_in_list(left: &WhenValue, right: &WhenValue) -> bool {
    if matches!(left, WhenValue::Bool(false)) {
        // Unset or false boolean context keys never belong to a value list.
        return false;
    }
    match right {
        WhenValue::Json(serde_json::Value::Array(items)) => {
            items.iter().any(|item| json_item_matches(left, item))
        }
        WhenValue::Json(serde_json::Value::Object(map)) => map
            .values()
            .any(|item| json_item_matches(left, item)),
        WhenValue::Str(text) => {
            let left_string = left.as_string();
            if when_values_match(&left_string, text.trim()) {
                return true;
            }
            text.split([',', ' ', '\n', ';'])
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .any(|token| when_values_match(&left_string, token))
        }
        other => when_values_match(&left.as_string(), &other.as_string()),
    }
}

#[derive(Clone, Debug, PartialEq)]
enum WhenToken {
    LParen,
    RParen,
    And,
    Or,
    Not,
    Eq,
    Neq,
    Match,
    NotMatch,
    Gt,
    Gte,
    Lt,
    Lte,
    Word(String),
    Str(String),
}

const MAX_WHEN_EXPR_BYTES: usize = 16 * 1024;
const MAX_WHEN_TOKENS: usize = 1024;
const MAX_WHEN_DEPTH: usize = 64;
const MAX_WHEN_REGEX_BYTES: usize = 1024;
const WHEN_REGEX_CACHE_LIMIT: usize = 256;

const WHEN_FANCY_BACKTRACK_LIMIT: usize = 100_000;

/// Compiled `when` regex. The linear-time `regex` crate handles the common
/// case; patterns with look-around or backreferences (used heavily by GitLens
/// and GitHub PR view/item `when` clauses) fall back to `fancy-regex` with a
/// bounded backtracking budget.
enum WhenRegex {
    Native(regex::Regex),
    Fancy(fancy_regex::Regex),
}

impl WhenRegex {
    fn is_match(&self, text: &str) -> bool {
        match self {
            WhenRegex::Native(re) => re.is_match(text),
            WhenRegex::Fancy(re) => re.is_match(text).unwrap_or(false),
        }
    }
}

static WHEN_REGEX_CACHE: LazyLock<Mutex<HashMap<String, Option<Arc<WhenRegex>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn compile_when_regex(pattern: &str) -> Option<Arc<WhenRegex>> {
    if pattern.len() > MAX_WHEN_REGEX_BYTES {
        return None;
    }
    {
        let cache = WHEN_REGEX_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(hit) = cache.get(pattern) {
            return hit.clone();
        }
    }
    let compiled = if let Ok(re) = regex::Regex::new(pattern) {
        Some(Arc::new(WhenRegex::Native(re)))
    } else {
        let mut builder = fancy_regex::RegexBuilder::new(pattern);
        builder.backtrack_limit(WHEN_FANCY_BACKTRACK_LIMIT);
        builder
            .build()
            .ok()
            .map(|re| Arc::new(WhenRegex::Fancy(re)))
    };
    let mut cache = WHEN_REGEX_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.len() >= WHEN_REGEX_CACHE_LIMIT {
        cache.clear();
    }
    cache.insert(pattern.to_string(), compiled.clone());
    compiled
}

fn tokenize_when(input: &str) -> Option<Vec<WhenToken>> {
    if input.len() > MAX_WHEN_EXPR_BYTES {
        return None;
    }
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if tokens.len() >= MAX_WHEN_TOKENS {
            return None;
        }
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        let next = chars.get(i + 1).copied();
        match (c, next) {
            ('&', Some('&')) => {
                tokens.push(WhenToken::And);
                i += 2;
            }
            ('|', Some('|')) => {
                tokens.push(WhenToken::Or);
                i += 2;
            }
            ('=', Some('=')) => {
                tokens.push(WhenToken::Eq);
                i += 2;
            }
            ('=', Some('~')) => {
                tokens.push(WhenToken::Match);
                i += 2;
            }
            ('!', Some('=')) => {
                tokens.push(WhenToken::Neq);
                i += 2;
            }
            ('!', Some('~')) => {
                tokens.push(WhenToken::NotMatch);
                i += 2;
            }
            ('!', _) => {
                tokens.push(WhenToken::Not);
                i += 1;
            }
            ('>', Some('=')) => {
                tokens.push(WhenToken::Gte);
                i += 2;
            }
            ('>', _) => {
                tokens.push(WhenToken::Gt);
                i += 1;
            }
            ('<', Some('=')) => {
                tokens.push(WhenToken::Lte);
                i += 2;
            }
            ('<', _) => {
                tokens.push(WhenToken::Lt);
                i += 1;
            }
            ('(', _) => {
                tokens.push(WhenToken::LParen);
                i += 1;
            }
            (')', _) => {
                tokens.push(WhenToken::RParen);
                i += 1;
            }
            ('\'', _) | ('"', _) => {
                let quote = c;
                i += 1;
                let mut value = String::new();
                while i < chars.len() {
                    let ch = chars[i];
                    if ch == '\\' && i + 1 < chars.len() {
                        value.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    if ch == quote {
                        i += 1;
                        break;
                    }
                    value.push(ch);
                    i += 1;
                }
                tokens.push(WhenToken::Str(value));
            }
            ('/', _) => {
                // A '//...' comment at the start of an expression is not
                // part of the grammar; treat it as a regex if it closes.
                let start = i;
                i += 1;
                let mut pattern = String::new();
                let mut closed = false;
                while i < chars.len() {
                    let ch = chars[i];
                    if ch == '\\' && i + 1 < chars.len() {
                        pattern.push(ch);
                        pattern.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    if ch == '/' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    pattern.push(ch);
                    i += 1;
                }
                if !closed {
                    i = start + 1;
                    tokens.push(WhenToken::Word("/".to_string()));
                    continue;
                }
                let mut flags = String::new();
                while i < chars.len() && chars[i].is_ascii_alphabetic() {
                    flags.push(chars[i]);
                    i += 1;
                }
                let mut prefix = String::new();
                for flag in ['i', 'm', 's'] {
                    if flags.contains(flag) {
                        prefix.push(flag);
                    }
                }
                if !prefix.is_empty() {
                    pattern = format!("(?{prefix}){pattern}");
                }
                tokens.push(WhenToken::Str(pattern));
            }
            _ => {
                let start = i;
                while i < chars.len() {
                    let ch = chars[i];
                    if ch.is_whitespace()
                        || matches!(
                            ch,
                            '(' | ')' | '!' | '=' | '~' | '&' | '|' | '>' | '<'
                        )
                    {
                        break;
                    }
                    i += 1;
                }
                if i == start {
                    i += 1;
                    continue;
                }
                tokens.push(WhenToken::Word(chars[start..i].iter().collect()));
            }
        }
    }
    Some(tokens)
}

struct WhenParser<'a> {
    tokens: &'a [WhenToken],
    pos: usize,
    ctx: &'a KeyContext,
    depth: usize,
}

impl<'a> WhenParser<'a> {
    fn peek(&self) -> Option<&WhenToken> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&WhenToken> {
        let token = self.tokens.get(self.pos);
        if token.is_some() {
            self.pos += 1;
        }
        token
    }

    fn expr_or(&mut self) -> bool {
        let mut left = self.expr_and();
        while matches!(self.peek(), Some(WhenToken::Or)) {
            self.pos += 1;
            let right = self.expr_and();
            left = left || right;
        }
        left
    }

    fn expr_and(&mut self) -> bool {
        let mut left = self.expr_unary();
        while matches!(self.peek(), Some(WhenToken::And)) {
            self.pos += 1;
            let right = self.expr_unary();
            left = left && right;
        }
        left
    }

    fn expr_unary(&mut self) -> bool {
        match self.peek() {
            Some(WhenToken::Not) => {
                if self.depth >= MAX_WHEN_DEPTH {
                    return false;
                }
                self.pos += 1;
                self.depth += 1;
                let value = self.expr_unary();
                self.depth -= 1;
                !value
            }
            Some(WhenToken::LParen) => {
                if self.depth >= MAX_WHEN_DEPTH {
                    return false;
                }
                self.pos += 1;
                self.depth += 1;
                let value = self.expr_or();
                self.depth -= 1;
                if matches!(self.peek(), Some(WhenToken::RParen)) {
                    self.pos += 1;
                }
                value
            }
            _ => self.comparison(),
        }
    }

    fn comparison(&mut self) -> bool {
        let left = self.left_value();
        if let Some(WhenToken::Word(word)) = self.peek() {
            if word == "in" {
                self.pos += 1;
                let right = self.right_lookup_value();
                return value_in_list(&left, &right);
            }
            if word == "not" {
                if matches!(
                    self.tokens.get(self.pos + 1),
                    Some(WhenToken::Word(next)) if next == "in"
                ) {
                    self.pos += 2;
                    let right = self.right_lookup_value();
                    return !value_in_list(&left, &right);
                }
            }
        }
        let operator = match self.peek() {
            Some(WhenToken::Eq) => Some(WhenToken::Eq),
            Some(WhenToken::Neq) => Some(WhenToken::Neq),
            Some(WhenToken::Match) => Some(WhenToken::Match),
            Some(WhenToken::NotMatch) => Some(WhenToken::NotMatch),
            Some(WhenToken::Gt) => Some(WhenToken::Gt),
            Some(WhenToken::Gte) => Some(WhenToken::Gte),
            Some(WhenToken::Lt) => Some(WhenToken::Lt),
            Some(WhenToken::Lte) => Some(WhenToken::Lte),
            _ => None,
        };
        if let Some(op) = operator {
            self.pos += 1;
            let right = self.right_value();
            match op {
                WhenToken::Eq => values_equal(&left, &right),
                WhenToken::Neq => !values_equal(&left, &right),
                WhenToken::Match => regex_matches(&left, &right),
                WhenToken::NotMatch => !regex_matches(&left, &right),
                WhenToken::Gt => ordered_compare(&left, &right).is_some_and(|o| o.is_gt()),
                WhenToken::Gte => {
                    ordered_compare(&left, &right).is_some_and(|o| o.is_gt() || o.is_eq())
                }
                WhenToken::Lt => ordered_compare(&left, &right).is_some_and(|o| o.is_lt()),
                WhenToken::Lte => {
                    ordered_compare(&left, &right).is_some_and(|o| o.is_lt() || o.is_eq())
                }
                _ => false,
            }
        } else {
            left.truthy()
        }
    }

    fn right_lookup_value(&mut self) -> WhenValue {
        match self.next().cloned() {
            Some(WhenToken::Word(word)) => match word.as_str() {
                "true" => WhenValue::Bool(true),
                "false" => WhenValue::Bool(false),
                _ => {
                    if let Some(value) = self.ctx.lookup_opt(&word) {
                        value
                    } else if let Ok(num) = word.parse::<f64>() {
                        WhenValue::Num(num)
                    } else {
                        WhenValue::Str(word)
                    }
                }
            },
            Some(WhenToken::Str(value)) => WhenValue::Str(value),
            _ => WhenValue::Bool(false),
        }
    }

    fn left_value(&mut self) -> WhenValue {
        match self.next().cloned() {
            Some(WhenToken::Word(word)) => match word.as_str() {
                "true" => WhenValue::Bool(true),
                "false" => WhenValue::Bool(false),
                _ => self.ctx.lookup(&word),
            },
            Some(WhenToken::Str(value)) => WhenValue::Str(value),
            _ => WhenValue::Bool(false),
        }
    }

    fn right_value(&mut self) -> WhenValue {
        match self.next().cloned() {
            Some(WhenToken::Word(word)) => match word.as_str() {
                "true" => WhenValue::Bool(true),
                "false" => WhenValue::Bool(false),
                _ => {
                    if let Ok(num) = word.parse::<f64>() {
                        WhenValue::Num(num)
                    } else {
                        WhenValue::Str(word)
                    }
                }
            },
            Some(WhenToken::Str(value)) => WhenValue::Str(value),
            _ => WhenValue::Bool(false),
        }
    }
}

fn values_equal(a: &WhenValue, b: &WhenValue) -> bool {
    match (a, b) {
        (WhenValue::Bool(x), WhenValue::Bool(y)) => x == y,
        (WhenValue::Num(x), WhenValue::Num(y)) => (x - y).abs() < f64::EPSILON,
        (WhenValue::Str(x), WhenValue::Str(y)) => x == y,
        _ => a.as_string() == b.as_string(),
    }
}

fn when_number(value: &WhenValue) -> Option<f64> {
    match value {
        WhenValue::Num(n) => Some(*n),
        WhenValue::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        WhenValue::Str(s) => s.trim().parse::<f64>().ok(),
        WhenValue::Json(serde_json::Value::Number(n)) => n.as_f64(),
        WhenValue::Json(serde_json::Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        WhenValue::Json(serde_json::Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn ordered_compare(a: &WhenValue, b: &WhenValue) -> Option<std::cmp::Ordering> {
    let x = when_number(a)?;
    let y = when_number(b)?;
    x.partial_cmp(&y)
}

fn regex_matches(value: &WhenValue, pattern: &WhenValue) -> bool {
    let pattern = pattern.as_string();
    compile_when_regex(&pattern)
        .map(|re| re.is_match(&value.as_string()))
        .unwrap_or(false)
}

impl KeyContext {
    fn lookup(&self, key: &str) -> WhenValue {
        self.lookup_opt(key).unwrap_or(WhenValue::Bool(false))
    }

    fn lookup_opt(&self, key: &str) -> Option<WhenValue> {
        if let Some(value) = self.extra.get(key) {
            return Some(WhenValue::from_json(value));
        }
        let boolean = |value: bool| Some(WhenValue::Bool(value));
        let string = |value: &str| Some(WhenValue::Str(value.to_string()));
        match key {
            "editorTextFocus" => boolean(self.editor_text_focus),
            "editorFocus" => boolean(self.editor_focus),
            "findInputFocus" => boolean(self.find_input_focus),
            "findWidgetVisible" => boolean(self.find_widget_visible),
            "searchInputFocus" => boolean(self.search_input_focus),
            "searchFocus" => boolean(self.search_focus),
            "replaceInputFocus" => boolean(self.replace_input_focus),
            "replaceActive" | "searchReplaceActive" => boolean(self.replace_active),
            "explorerFocus" | "explorerViewletFocus" | "filesExplorerFocus" => {
                boolean(self.explorer_focus)
            }
            "explorerViewletVisible" => boolean(self.explorer_viewlet_visible),
            "searchViewletVisible" => boolean(self.search_viewlet_visible),
            "searchViewletFocus" => boolean(self.search_focus),
            "sideBarFocus" => boolean(self.sidebar_focus),
            "sideBarVisible" => boolean(self.side_bar_visible),
            "activityBarVisible" => boolean(self.activity_bar_visible),
            "statusBarVisible" => boolean(self.status_bar_visible),
            "panelVisible" => boolean(self.panel_visible),
            "paletteFocus" => boolean(self.palette_focus),
            "inQuickOpen" | "quickInputVisible" => boolean(self.quick_input_visible),
            "quickPickVisible" => boolean(self.quick_pick_visible),
            "inputBoxVisible" => boolean(self.input_box_visible),
            "confirmDialogVisible" => boolean(self.confirm_dialog_visible),
            "terminalFocus" => boolean(self.terminal_focus),
            "terminalIsOpen" => boolean(self.terminal_is_open),
            "terminalProcessSupported" => boolean(self.terminal_process_supported),
            "panelFocus" => boolean(self.panel_focus),
            "inputFocus" => boolean(self.input_focus),
            "textInputFocus" => boolean(self.text_input_focus),
            "suggestWidgetVisible" | "inSuggestionWidget" => {
                boolean(self.suggest_widget_visible)
            }
            "parameterHintsVisible" => boolean(self.parameter_hints_visible),
            "renameInputVisible" | "renameInputFocus" => boolean(self.rename_input_visible),
            "editorHasSelection" => boolean(self.has_selection),
            "editorHasMultipleSelections" => boolean(self.has_multiple_selections),
            "editorIsOpen" => boolean(self.editor_is_open),
            "resourceIsUntitled" => boolean(self.resource_is_untitled),
            "resourceIsDirty" | "activeEditorIsDirty" => boolean(self.resource_is_dirty),
            "activeEditorGroupEmpty" => boolean(self.active_editor_group_empty),
            "editorReadonly" => boolean(self.readonly),
            "canNavigateBack" => boolean(self.can_navigate_back),
            "canNavigateForward" => boolean(self.can_navigate_forward),
            "canToggleWordWrap" => boolean(self.can_toggle_word_wrap),
            "editorWordWrap" => boolean(self.editor_word_wrap),
            "panelMaximized" => boolean(self.panel_maximized),
            "inZenMode" | "zenMode" => boolean(self.in_zen_mode),
            "inDebugMode" => boolean(
                self.in_debug_mode || self.debug_state != DebugContextState::Inactive,
            ),
            "debugState" => string(self.debug_state.as_str()),
            "debugType" => self
                .debug_type
                .as_deref()
                .filter(|kind| !kind.is_empty())
                .map(|kind| WhenValue::Str(kind.to_string())),
            "debugPaused" => boolean(self.debug_paused),
            "inDebugRepl" | "debugConsoleFocus" => boolean(self.debug_console_focus),
            "diffEditorFocus" => boolean(self.diff_editor_focus),
            "mergeEditorFocus" => boolean(self.merge_editor_focus),
            "focusedView" => self
                .focused_view
                .as_deref()
                .filter(|id| !id.is_empty())
                .map(|id| WhenValue::Str(id.to_string())),
            "activeEditor" => self
                .active_editor
                .filter(|id| !id.is_empty())
                .map(|id| WhenValue::Str(id.to_string())),
            "activeEditorAvailableEditorIds" => {
                string(&self.active_editor_available_editor_ids)
            }
            "workbenchState" => string(if self.workbench_state.is_empty() {
                "empty"
            } else {
                self.workbench_state
            }),
            "workspacePlatform" => string(if cfg!(target_os = "windows") {
                "windows"
            } else if cfg!(target_os = "macos") {
                "mac"
            } else {
                "linux"
            }),
            "shellExecutionSupported"
            | "processExecutionSupported"
            | "customExecutionSupported" => boolean(true),
            "notebookEditorFocused" => boolean(false),
            "resourceLangId" | "editorLangId" => string(&self.resource_language),
            "resourceScheme" => string(&self.resource_scheme),
            "resourceFilename" => string(&self.resource_filename),
            "resourceExtname" => string(&self.resource_extname),
            "resourceDirname" => string(&self.resource_dirname),
            "resourcePath" => string(&self.resource_path),
            "resource" => {
                if self.resource_path.is_empty() {
                    Some(WhenValue::Str(String::new()))
                } else if self.resource_scheme == "file" || self.resource_scheme.is_empty() {
                    Some(WhenValue::Str(format!("file://{}", self.resource_path)))
                } else {
                    Some(WhenValue::Str(format!(
                        "{}://{}",
                        self.resource_scheme, self.resource_path
                    )))
                }
            }
            "focus" => boolean(true),
            _ => None,
        }
    }

    pub fn eval(&self, when: &str) -> bool {
        if when.trim().is_empty() {
            return true;
        }
        let Some(tokens) = tokenize_when(when) else {
            return false;
        };
        if tokens.is_empty() {
            return true;
        }
        let mut parser = WhenParser {
            tokens: &tokens,
            pos: 0,
            ctx: self,
            depth: 0,
        };
        let value = parser.expr_or();
        // Reject trailing tokens instead of silently ignoring malformed
        // clauses (for example `foo in bar baz`).
        parser.pos == tokens.len() && value
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keybinding {
    pub keys: Vec<Chord>,
    pub command: String,
    pub when: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Keymap {
    bindings: Vec<Keybinding>,
    /// Default display labels per command id.
    labels: HashMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    /// A binding matched completely.
    Exact(String),
    /// The sequence is a prefix of at least one binding; wait for more keys.
    Prefix,
    None,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::with_defaults()
    }
}

fn default_bindings() -> Vec<Keybinding> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for cmd in COMMANDS {
        let Some(key) = cmd.keybinding else { continue };
        let Some(keys) = parse_sequence(key) else {
            continue;
        };
        if !seen.insert(keys.clone()) {
            continue;
        }
        // Editor-editing, selection and navigation commands only fire when the
        // editor has focus; file and view commands are global.
        let when = if cmd.id == "edit.find" {
            Some("!findInputFocus".to_string())
        } else if matches!(
            cmd.id,
            "editor.action.nextMatchFindAction" | "editor.action.previousMatchFindAction"
        ) {
            Some("editorFocus".to_string())
        } else if cmd.id.starts_with("editor.")
            || matches!(
                cmd.group,
                CommandGroup::Edit | CommandGroup::Selection | CommandGroup::Go
            )
        {
            Some("editorTextFocus".to_string())
        } else {
            None
        };
        out.push(Keybinding {
            keys,
            command: cmd.id.to_string(),
            when,
        });
    }
    // Extra defaults not shown in the command table keybinding column.
    for (key, command, when) in [
        ("ctrl+shift+z", "edit.redo", Some("editorTextFocus")),
        ("ctrl+shift+p", "view.command_palette", None),
        // F5 starts a session when idle and continues the active session while
        // debugging, matching VS Code's context-dependent F5.
        ("f5", "debug.continue", Some("inDebugMode")),
        // VS Code's navigation history chords are global on Linux.
        ("ctrl+alt+-", "go.back", None),
        ("ctrl+shift+-", "go.forward", None),
        // VS Code Linux secondary Add Cursor Above/Below bindings.
        (
            "ctrl+shift+up",
            "editor.action.insertCursorAbove",
            Some("editorTextFocus"),
        ),
        (
            "ctrl+shift+down",
            "editor.action.insertCursorBelow",
            Some("editorTextFocus"),
        ),
        // VS Code renames from the Explorer with F2 and deletes with Delete;
        // both share editor keys but are scoped by the focus context.
        ("f2", "explorer.rename", Some("explorerFocus")),
        // Copy Path / Copy Relative Path use plain chords outside the editor
        // and Ctrl+K chords while the editor has text focus (VS Code Linux).
        ("ctrl+alt+c", "explorer.copy_path", Some("!editorTextFocus")),
        ("ctrl+k ctrl+alt+c", "explorer.copy_path", Some("editorTextFocus")),
        (
            "ctrl+shift+alt+c",
            "explorer.copy_relative_path",
            Some("!editorTextFocus"),
        ),
        (
            "ctrl+k ctrl+shift+alt+c",
            "explorer.copy_relative_path",
            Some("editorTextFocus"),
        ),
        // Reveal in OS is Ctrl+Alt+R outside the editor (Linux) and Ctrl+K R
        // for the active file everywhere, matching VS Code.
        (
            "ctrl+alt+r",
            "explorer.reveal_in_os",
            Some("!editorTextFocus"),
        ),
        ("ctrl+k r", "explorer.reveal_in_os", None),
        // Explorer cut/copy/paste share Ctrl+X/C/V with the editor text
        // commands and are scoped by Explorer focus so editor copy still wins
        // in the editor.
        ("ctrl+x", "explorer.cut", Some("explorerFocus")),
        ("ctrl+c", "explorer.copy", Some("explorerFocus")),
        ("ctrl+v", "explorer.paste", Some("explorerFocus")),
        // Undo/redo share Ctrl+Z/Y and Ctrl+Shift+Z with the editor and route
        // to the Explorer file-operation stack while the Explorer has focus.
        ("ctrl+z", "edit.undo", Some("explorerFocus")),
        ("ctrl+y", "edit.redo", Some("explorerFocus")),
        ("ctrl+shift+z", "edit.redo", Some("explorerFocus")),
        // Diff and merge navigation share F7/Shift+F7, scoped by focus.
        ("f7", "diff.next_hunk", Some("diffEditorFocus")),
        ("shift+f7", "diff.prev_hunk", Some("diffEditorFocus")),
        ("f7", "merge.next_conflict", Some("mergeEditorFocus")),
        ("shift+f7", "merge.prev_conflict", Some("mergeEditorFocus")),
    ] {
        if let Some(keys) = parse_sequence(key) {
            // Do not duplicate a command+keys+context binding already present.
            if out.iter().any(|b| {
                b.keys == keys
                    && b.command == command
                    && b.when.as_deref() == when
            }) {
                continue;
            }
            // Later defaults override earlier ones for the same key sequence.
            out.retain(|b| {
                b.keys != keys
                    || b.when.as_deref() != when.map(str::to_string).as_deref()
            });
            out.push(Keybinding {
                keys,
                command: command.to_string(),
                when: when.map(str::to_string),
            });
        }
    }
    out
}

pub fn parse_sequence(text: &str) -> Option<Vec<Chord>> {
    let mut chords = Vec::new();
    for token in text.split_whitespace() {
        chords.push(Chord::parse(token)?);
    }
    if chords.is_empty() {
        None
    } else {
        Some(chords)
    }
}

const MAX_USER_KEYBINDINGS_BYTES: u64 = 4 * 1024 * 1024;

fn ensure_user_keybindings_file(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{}: refusing symlinked keybindings file",
            path.display()
        )),
        Ok(meta) if !meta.file_type().is_file() => Err(format!(
            "{}: keybindings path is not a regular file",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn read_user_keybindings_array(path: &Path) -> Result<Vec<Value>, String> {
    ensure_user_keybindings_file(path)?;
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if text.len() as u64 > MAX_USER_KEYBINDINGS_BYTES {
        return Err(format!(
            "{}: keybindings file exceeds {MAX_USER_KEYBINDINGS_BYTES} bytes",
            path.display()
        ));
    }
    let value = parse_jsonc(&text)
        .map_err(|e| format!("{}: malformed keybindings JSON: {e}", path.display()))?;
    match value {
        Value::Array(items) => Ok(items),
        _ => Err(format!("{}: expected a JSON array", path.display())),
    }
}

fn write_user_keybindings_array(path: &Path, items: &[Value]) -> Result<(), String> {
    let pretty = serde_json::to_string_pretty(&Value::Array(items.to_vec()))
        .map_err(|e| e.to_string())?;
    crate::services::persist::write_atomic(path, &format!("{pretty}\n"))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Set (or replace) the user keybinding for one command in
/// `keybindings.json`. Existing positive entries and `-command` removal
/// markers for the command are replaced so the keyboard shortcuts editor
/// writes a single authoritative user override per command.
pub fn write_user_keybinding(
    path: &Path,
    key: &str,
    command: &str,
    when: Option<&str>,
) -> Result<(), String> {
    let key = key.trim();
    let command = command.trim();
    if parse_sequence(key).is_none() {
        return Err(format!("keybindings: cannot parse key {key:?}"));
    }
    if command.is_empty() || command.starts_with('-') {
        return Err("keybindings: invalid command id".to_string());
    }
    let mut items = read_user_keybindings_array(path)?;
    let removal = format!("-{command}");
    items.retain(|item| {
        item.get("command")
            .and_then(Value::as_str)
            .is_none_or(|existing| existing != command && existing != removal)
    });
    let mut entry = Map::new();
    entry.insert("key".to_string(), Value::String(key.to_string()));
    entry.insert("command".to_string(), Value::String(command.to_string()));
    if let Some(when) = when.map(str::trim).filter(|w| !w.is_empty()) {
        entry.insert("when".to_string(), Value::String(when.to_string()));
    }
    items.push(Value::Object(entry));
    write_user_keybindings_array(path, &items)
}

/// Remove every user keybinding override for one command (including
/// `-command` removal markers), restoring the default binding set.
pub fn remove_user_keybinding(path: &Path, command: &str) -> Result<(), String> {
    let command = command.trim();
    if command.is_empty() {
        return Ok(());
    }
    let mut items = read_user_keybindings_array(path)?;
    let removal = format!("-{command}");
    let before = items.len();
    items.retain(|item| {
        item.get("command")
            .and_then(Value::as_str)
            .is_none_or(|existing| existing != command && existing != removal)
    });
    if items.len() == before {
        return Ok(());
    }
    write_user_keybindings_array(path, &items)
}

/// One keybinding contributed by an extension manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionKeybinding {
    pub key: String,
    pub command: String,
    pub when: Option<String>,
    pub mac: Option<String>,
    pub linux: Option<String>,
    pub win: Option<String>,
}

#[derive(Deserialize)]
struct RawBinding {
    key: String,
    command: String,
    #[serde(default)]
    when: Option<String>,
}

impl Keymap {
    pub fn with_defaults() -> Self {
        let bindings = default_bindings();
        let mut labels = HashMap::new();
        for b in &bindings {
            let label = b
                .keys
                .iter()
                .map(|c| c.display())
                .collect::<Vec<_>>()
                .join(" ");
            labels.entry(b.command.clone()).or_insert(label);
        }
        Keymap { bindings, labels }
    }

    /// Overlay a VS Code-style keybindings.json. Malformed entries are
    /// returned as warnings and skipped.
    pub fn load_user(&mut self, path: &Path) -> Vec<String> {
        let mut warnings = Vec::new();
        let text = match super::read_text_file_limited(path, super::MAX_WORKSPACE_TEXT_BYTES) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return warnings,
            Err(e) => {
                warnings.push(format!("{}: {e}", path.display()));
                return warnings;
            }
        };
        let value = match parse_jsonc(&text) {
            Ok(v) => v,
            Err(e) => {
                warnings.push(format!("{}: {e}", path.display()));
                return warnings;
            }
        };
        let items = match value.as_array() {
            Some(items) => items.clone(),
            None => {
                warnings.push(format!("{}: expected a JSON array", path.display()));
                return warnings;
            }
        };
        for item in items {
            let raw: RawBinding = match serde_json::from_value(item) {
                Ok(raw) => raw,
                Err(e) => {
                    warnings.push(format!("keybindings entry skipped: {e}"));
                    continue;
                }
            };
            let Some(keys) = parse_sequence(&raw.key) else {
                warnings.push(format!("keybindings: cannot parse key {:?}", raw.key));
                continue;
            };
            if let Some(removed) = raw.command.strip_prefix('-') {
                self.bindings.retain(|b| {
                    !(b.keys == keys
                        && b.command == removed
                        && (raw.when.is_none() || b.when.as_deref() == raw.when.as_deref()))
                });
                continue;
            }
            // A user binding replaces defaults and earlier user bindings on
            // the same keys with the same when clause.
            self.bindings
                .retain(|b| !(b.keys == keys && b.when.as_deref() == raw.when.as_deref()));
            self.bindings.push(Keybinding {
                keys,
                command: raw.command,
                when: raw.when,
            });
        }
        warnings
    }

    /// Register keybindings contributed by extension manifests. Call before
    /// [`Self::load_user`] so the user's keybindings.json still wins.
    pub fn load_extension_bindings(&mut self, bindings: &[ExtensionKeybinding]) -> Vec<String> {
        let mut warnings = Vec::new();
        for raw in bindings {
            let command = raw.command.trim();
            if command.is_empty() {
                continue;
            }
            let platform_key = if cfg!(target_os = "macos") {
                raw.mac.as_deref()
            } else if cfg!(target_os = "windows") {
                raw.win.as_deref()
            } else {
                raw.linux.as_deref()
            };
            let key = platform_key
                .filter(|key| !key.trim().is_empty())
                .unwrap_or(raw.key.as_str());
            if key.trim().is_empty() {
                continue;
            }
            let Some(keys) = parse_sequence(key) else {
                warnings.push(format!(
                    "extension keybinding for {}: cannot parse key {:?}",
                    raw.command, key
                ));
                continue;
            };
            if let Some(removed) = command.strip_prefix('-') {
                self.bindings.retain(|b| {
                    !(b.keys == keys
                        && b.command == removed
                        && (raw.when.is_none() || b.when.as_deref() == raw.when.as_deref()))
                });
                continue;
            }
            self.bindings.retain(|b| {
                !(b.keys == keys && b.when.as_deref() == raw.when.as_deref())
            });
            let label = keys
                .iter()
                .map(|c| c.display())
                .collect::<Vec<_>>()
                .join(" ");
            self.labels.entry(command.to_string()).or_insert(label);
            self.bindings.push(Keybinding {
                keys,
                command: command.to_string(),
                when: raw.when.clone(),
            });
        }
        warnings
    }

    pub fn bindings(&self) -> &[Keybinding] {
        &self.bindings
    }

    pub fn display_for(&self, command: &str) -> Option<&str> {
        self.labels.get(command).map(String::as_str)
    }

    /// Look up a chord sequence in the given context.
    pub fn lookup(&self, keys: &[Chord], ctx: &KeyContext) -> Lookup {
        let mut prefix = false;
        // Later bindings win: defaults < extension contributions < user.
        for b in self.bindings.iter().rev() {
            if b.keys.len() < keys.len() || b.keys[..keys.len()] != *keys {
                continue;
            }
            if let Some(when) = &b.when {
                if !ctx.eval(when) {
                    continue;
                }
            }
            if b.keys.len() == keys.len() {
                return Lookup::Exact(b.command.clone());
            }
            prefix = true;
        }
        if prefix {
            Lookup::Prefix
        } else {
            Lookup::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn ctx_editor() -> KeyContext {
        KeyContext {
            editor_text_focus: true,
            ..Default::default()
        }
    }

    #[test]
    fn f5_starts_debugging_when_idle_and_continues_while_debugging() {
        let km = Keymap::with_defaults();
        let chord = Chord::parse("f5").unwrap();
        assert_eq!(
            km.lookup(&[chord.clone()], &KeyContext::default()),
            Lookup::Exact("run.start".into())
        );
        let debugging = KeyContext {
            in_debug_mode: true,
            ..Default::default()
        };
        assert_eq!(
            km.lookup(&[chord], &debugging),
            Lookup::Exact("debug.continue".into())
        );
        assert_eq!(km.display_for("debug.continue"), Some("F5"));
    }

    #[test]
    fn parses_chords_and_sequences() {
        let c = Chord::parse("Ctrl+Shift+P").unwrap();
        assert_eq!(c.key, "p");
        assert!(c.ctrl && c.shift && !c.alt);
        assert_eq!(c.display(), "Ctrl+Shift+P");
        let seq = parse_sequence("ctrl+k ctrl+s").unwrap();
        assert_eq!(seq.len(), 2);
        assert_eq!(Chord::parse("ctrl+shift+z").unwrap().key, "z");
        assert_eq!(Chord::parse("ctrl+`").unwrap().key, "`");
        assert_eq!(Chord::parse("f12").unwrap().key, "f12");
        assert_eq!(Chord::parse("ctrl+/").unwrap().key, "/");
        let plus = Chord::parse("ctrl++").unwrap();
        assert_eq!(plus.key, "+");
        assert!(plus.ctrl);
        assert_eq!(Chord::parse("+").unwrap().key, "+");
    }

    #[test]
    fn rejects_invalid_chords_and_sequence_tokens() {
        assert!(Chord::parse("").is_none());
        assert!(Chord::parse("ctrl").is_none());
        assert!(Chord::parse("ctrl+").is_none());
        assert!(Chord::parse("p+ctrl").is_none());
        assert!(Chord::parse("ctrl+p+q").is_none());
        assert!(Chord::parse("ctrl+bogus+p").is_none());
        assert!(Chord::parse("ctrl shift p").is_none());
        assert!(parse_sequence("").is_none());
        assert!(parse_sequence("   ").is_none());
        assert!(parse_sequence("ctrl shift p").is_none());
        assert!(parse_sequence("ctrl+k bogus").is_none());
    }

    #[test]
    fn line_move_and_copy_chords_are_editor_only() {
        let km = Keymap::with_defaults();
        for (key, command) in [
            ("alt+up", "edit.move_line_up"),
            ("alt+down", "edit.move_line_down"),
            ("ctrl+shift+alt+up", "edit.copy_line_up"),
            ("ctrl+shift+alt+down", "edit.copy_line_down"),
        ] {
            let chord = Chord::parse(key).unwrap();
            assert_eq!(
                km.lookup(&[chord.clone()], &ctx_editor()),
                Lookup::Exact(command.into())
            );
            assert_eq!(km.lookup(&[chord], &KeyContext::default()), Lookup::None);
        }
    }

    #[test]
    fn add_cursor_above_below_chords_match_vscode_linux() {
        let km = Keymap::with_defaults();
        for (key, command) in [
            ("shift+alt+up", "editor.action.insertCursorAbove"),
            ("shift+alt+down", "editor.action.insertCursorBelow"),
            ("ctrl+shift+up", "editor.action.insertCursorAbove"),
            ("ctrl+shift+down", "editor.action.insertCursorBelow"),
        ] {
            let chord = Chord::parse(key).unwrap();
            assert_eq!(
                km.lookup(&[chord.clone()], &ctx_editor()),
                Lookup::Exact(command.into())
            );
            assert_eq!(km.lookup(&[chord], &KeyContext::default()), Lookup::None);
        }
    }

    #[test]
    fn insert_line_above_and_below_chords_are_editor_only() {
        let km = Keymap::with_defaults();
        for (key, command) in [
            ("ctrl+shift+enter", "edit.insert_line_above"),
            ("ctrl+enter", "edit.insert_line_below"),
        ] {
            let chord = Chord::parse(key).unwrap();
            assert_eq!(
                km.lookup(&[chord.clone()], &ctx_editor()),
                Lookup::Exact(command.into())
            );
            assert_eq!(km.lookup(&[chord], &KeyContext::default()), Lookup::None);
        }
    }

    #[test]
    fn indent_and_outdent_line_chords_are_editor_only() {
        let km = Keymap::with_defaults();
        for (key, command) in [
            ("ctrl+]", "edit.indent_lines"),
            ("ctrl+[", "edit.outdent_lines"),
        ] {
            let chord = Chord::parse(key).unwrap();
            assert_eq!(
                km.lookup(&[chord.clone()], &ctx_editor()),
                Lookup::Exact(command.into())
            );
            assert_eq!(km.lookup(&[chord], &KeyContext::default()), Lookup::None);
        }
    }

    #[test]
    fn trim_trailing_whitespace_chord_is_editor_only() {
        let km = Keymap::with_defaults();
        let sequence = parse_sequence("ctrl+k ctrl+x").unwrap();
        assert_eq!(
            km.lookup(&sequence, &ctx_editor()),
            Lookup::Exact("edit.trim_trailing_whitespace".into())
        );
        assert_eq!(km.lookup(&sequence, &KeyContext::default()), Lookup::None);
    }

    #[test]
    fn shift_alt_a_toggles_block_comment_in_editor() {
        let km = Keymap::with_defaults();
        let chord = Chord::parse("shift+alt+a").unwrap();
        assert_eq!(
            km.lookup(&[chord.clone()], &ctx_editor()),
            Lookup::Exact("edit.toggle_block_comment".into())
        );
        assert_eq!(
            km.lookup(&[chord], &KeyContext::default()),
            Lookup::None
        );
    }

    #[test]
    fn editor_only_commands_are_scoped_out_of_terminal() {
        let km = Keymap::with_defaults();
        let terminal = KeyContext {
            terminal_focus: true,
            ..Default::default()
        };
        for key in [
            "ctrl+h",
            "ctrl+shift+k",
            "ctrl+g",
            "ctrl+z",
            "ctrl+a",
            "f12",
            "ctrl+shift+o",
            "home",
            "end",
        ] {
            let chord = Chord::parse(key).unwrap();
            assert_eq!(
                km.lookup(std::slice::from_ref(&chord), &terminal),
                Lookup::None,
                "{key} must not fire while terminal is focused"
            );
        }
        let editor = ctx_editor();
        let h = Chord::parse("ctrl+h").unwrap();
        assert_eq!(
            km.lookup(&[h], &editor),
            Lookup::Exact("edit.replace".into())
        );
        let g = Chord::parse("ctrl+g").unwrap();
        assert_eq!(km.lookup(&[g], &editor), Lookup::Exact("go.to_line".into()));
    }

    #[test]
    fn default_keymap_binds_core_commands() {
        let km = Keymap::with_defaults();
        let chord = Chord::parse("ctrl+shift+p").unwrap();
        assert_eq!(
            km.lookup(&[chord], &ctx_editor()),
            Lookup::Exact("view.command_palette".into())
        );
        let z = Chord::parse("ctrl+z").unwrap();
        assert_eq!(km.lookup(&[z.clone()], &KeyContext::default()), Lookup::None);
        assert_eq!(
            km.lookup(&[z], &ctx_editor()),
            Lookup::Exact("edit.undo".into())
        );
        let comma = Chord::parse("ctrl+,").unwrap();
        assert_eq!(
            km.lookup(&[comma], &ctx_editor()),
            Lookup::Exact("preferences.open_settings".into())
        );
    }

    #[test]
    fn chord_sequence_waits_for_second_key() {
        let km = Keymap::with_defaults();
        let first = Chord::parse("ctrl+k").unwrap();
        assert_eq!(km.lookup(&[first.clone()], &ctx_editor()), Lookup::Prefix);
        let second = Chord::parse("ctrl+t").unwrap();
        assert_eq!(
            km.lookup(&[first, second], &ctx_editor()),
            Lookup::Exact("preferences.color_theme".into())
        );
    }

    #[test]
    fn user_keybindings_override_remove_and_use_when() {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("bucode-keymap-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keybindings.json");
        std::fs::write(
            &path,
            r#"[
                // custom palette shortcut and an override with a context
                { "key": "ctrl+alt+p", "command": "view.command_palette" },
                { "key": "ctrl+b", "command": "-view.toggle_sidebar" },
                { "key": "ctrl+k ctrl+s", "command": "file.save_all", "when": "editorTextFocus" },
                { "key": "ctrl+x", "command": "edit.cut", "when": "!editorTextFocus && terminalFocus" }
            ]"#,
        )
        .unwrap();
        let mut km = Keymap::with_defaults();
        let warnings = km.load_user(&path);
        assert!(warnings.is_empty(), "{warnings:?}");
        let alt_p = Chord::parse("ctrl+alt+p").unwrap();
        assert_eq!(
            km.lookup(&[alt_p], &ctx_editor()),
            Lookup::Exact("view.command_palette".into())
        );
        // Removed default.
        let b = Chord::parse("ctrl+b").unwrap();
        assert_eq!(km.lookup(&[b], &ctx_editor()), Lookup::None);
        // Chord sequence with context.
        let k = Chord::parse("ctrl+k").unwrap();
        let s = Chord::parse("ctrl+s").unwrap();
        assert_eq!(km.lookup(&[k.clone()], &ctx_editor()), Lookup::Prefix);
        // ctrl+k is also the prefix of the global color-theme chord.
        assert_eq!(
            km.lookup(&[k.clone(), Chord::parse("ctrl+t").unwrap()], &KeyContext::default()),
            Lookup::Exact("preferences.color_theme".into())
        );
        assert_eq!(
            km.lookup(&[k, s], &ctx_editor()),
            Lookup::Exact("file.save_all".into())
        );
        // when with negation.
        let x = Chord::parse("ctrl+x").unwrap();
        let term = KeyContext {
            terminal_focus: true,
            ..Default::default()
        };
        assert_eq!(
            km.lookup(&[x.clone()], &term),
            Lookup::Exact("edit.cut".into())
        );
        assert_eq!(km.lookup(&[x], &ctx_editor()), Lookup::Exact("edit.cut".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explorer_cut_copy_paste_chords_are_explorer_focused() {
        let km = Keymap::with_defaults();
        let explorer = KeyContext {
            explorer_focus: true,
            ..Default::default()
        };
        let plain = KeyContext::default();
        for (key, command) in [
            ("ctrl+x", "explorer.cut"),
            ("ctrl+c", "explorer.copy"),
            ("ctrl+v", "explorer.paste"),
        ] {
            let chord = Chord::parse(key).unwrap();
            assert_eq!(
                km.lookup(std::slice::from_ref(&chord), &explorer),
                Lookup::Exact(command.into()),
                "{key} in explorer"
            );
            assert_eq!(
                km.lookup(&[chord], &ctx_editor()),
                Lookup::Exact(match command {
                    "explorer.cut" => "edit.cut".into(),
                    "explorer.copy" => "edit.copy".into(),
                    _ => "edit.paste".into(),
                })
            );
        }
        // Without editor or Explorer focus, the editor-scoped text commands do
        // not fire.
        for key in ["ctrl+x", "ctrl+c", "ctrl+v"] {
            let chord = Chord::parse(key).unwrap();
            assert_eq!(km.lookup(&[chord], &plain), Lookup::None, "{key} plain");
        }
    }

    #[test]
    fn explorer_undo_redo_share_editor_shortcuts_when_explorer_focused() {
        let km = Keymap::with_defaults();
        let explorer = KeyContext {
            explorer_focus: true,
            ..Default::default()
        };
        for (key, command) in [
            ("ctrl+z", "edit.undo"),
            ("ctrl+y", "edit.redo"),
            ("ctrl+shift+z", "edit.redo"),
        ] {
            let chord = Chord::parse(key).unwrap();
            assert_eq!(
                km.lookup(&[chord], &explorer),
                Lookup::Exact(command.into()),
                "{key} in explorer"
            );
        }
        // Editor focus still gets editor commands (the engine dispatches the
        // same command id and the workbench routes it by focus).
        let editor = ctx_editor();
        let undo = Chord::parse("ctrl+z").unwrap();
        assert_eq!(
            km.lookup(&[undo], &editor),
            Lookup::Exact("edit.undo".into())
        );
        // Explorer-scoped bindings do not fire without Explorer focus.
        let plain = KeyContext::default();
        let redo = Chord::parse("ctrl+y").unwrap();
        assert_eq!(km.lookup(&[redo], &plain), Lookup::None);
    }

    #[test]
    fn when_evaluator_rejects_oversized_deep_and_long_expressions() {
        let ctx = KeyContext::default();
        // Deep NOT/parenthesis nests are bounded instead of overflowing.
        assert!(!ctx.eval(&"!".repeat(MAX_WHEN_DEPTH * 4)));
        assert!(!ctx.eval(&format!("{}true{}", "(".repeat(MAX_WHEN_DEPTH * 4), ")".repeat(MAX_WHEN_DEPTH * 4))));
        // Oversized token streams are rejected.
        assert!(!ctx.eval(&"a ".repeat(MAX_WHEN_EXPR_BYTES)));
        assert!(!ctx.eval(&"x".repeat(MAX_WHEN_EXPR_BYTES + 1)));
        // Regexes are cached and oversized patterns are rejected.
        let mut ctx = KeyContext::default();
        ctx.extra
            .insert("file".into(), serde_json::Value::String("main.rs".into()));
        assert!(ctx.eval("file =~ /\\.rs$/"));
        assert!(ctx.eval("file =~ /\\.rs$/"));
        assert!(!ctx.eval(&format!("file =~ /{}x/", "a".repeat(MAX_WHEN_REGEX_BYTES))));
    }

    #[test]
    fn key_context_exposes_workbench_state_keys() {
        let mut ctx = KeyContext {
            explorer_viewlet_visible: true,
            side_bar_visible: true,
            activity_bar_visible: true,
            status_bar_visible: true,
            has_multiple_selections: true,
            editor_is_open: true,
            resource_is_untitled: true,
            resource_is_dirty: true,
            terminal_process_supported: true,
            terminal_is_open: true,
            replace_active: true,
            replace_input_focus: true,
            quick_input_visible: true,
            quick_pick_visible: true,
            confirm_dialog_visible: true,
            suggest_widget_visible: true,
            parameter_hints_visible: true,
            rename_input_visible: true,
            in_debug_mode: true,
            debug_paused: true,
            debug_console_focus: true,
            search_input_focus: true,
            active_editor_group_empty: true,
            ..Default::default()
        };
        ctx.extra
            .insert("replaceInputFocus".into(), serde_json::json!(true));
        assert!(ctx.eval("explorerViewletVisible && sideBarVisible"));
        assert!(ctx.eval("activityBarVisible && statusBarVisible"));
        assert!(ctx.eval("editorHasMultipleSelections && editorIsOpen"));
        assert!(ctx.eval("resourceIsUntitled && resourceIsDirty"));
        assert!(ctx.eval("terminalProcessSupported && terminalIsOpen"));
        assert!(ctx.eval("replaceActive && replaceInputFocus"));
        assert!(ctx.eval("inQuickOpen && quickPickVisible && confirmDialogVisible"));
        assert!(ctx.eval("suggestWidgetVisible && parameterHintsVisible"));
        assert!(ctx.eval("renameInputVisible && activeEditorGroupEmpty"));
        assert!(ctx.eval("inDebugMode && debugPaused && inDebugRepl"));
        assert!(ctx.eval("searchInputFocus"));
        assert!(!KeyContext::default().eval("explorerViewletVisible"));
        assert!(!KeyContext::default().eval("inDebugMode"));
        assert!(!KeyContext::default().eval("resourceIsDirty"));
    }

    #[test]
    fn focused_view_context_key_matches_view_ids_and_extension_overrides() {
        let mut ctx = KeyContext::default();
        assert!(!ctx.eval("focusedView"));
        assert!(!ctx.eval("focusedView == workbench.scm"));
        assert!(ctx.eval("focusedView != workbench.scm"));

        ctx.focused_view = Some("gitlens.views.branches".into());
        assert!(ctx.eval("focusedView"));
        assert!(ctx.eval("focusedView == gitlens.views.branches"));
        assert!(ctx.eval("focusedView =~ /^gitlens\\.views\\./"));
        assert!(!ctx.eval("focusedView == gitlens.views.commits"));
        assert!(ctx.eval("focusedView != workbench.scm"));

        // Empty ids behave like unset.
        ctx.focused_view = Some(String::new());
        assert!(!ctx.eval("focusedView"));

        // Extension setContext overrides the built-in key.
        ctx.focused_view = Some("gitlens.views.branches".into());
        ctx.extra
            .insert("focusedView".into(), serde_json::json!("overridden"));
        assert!(ctx.eval("focusedView == overridden"));
        assert!(!ctx.eval("focusedView == gitlens.views.branches"));
    }

    #[test]
    fn workspace_state_platform_and_active_editor_context_keys() {
        let mut ctx = KeyContext::default();
        assert!(ctx.eval("workbenchState == empty"));
        assert!(!ctx.eval("workbenchState == folder"));
        assert!(ctx.eval("!activeEditor"));
        assert!(ctx.eval("activeEditor != workbench.editors.files.textFileEditor"));
        let platform = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "mac"
        } else {
            "linux"
        };
        assert!(ctx.eval(&format!("workspacePlatform == {platform}")));
        assert!(ctx.eval("workspacePlatform != webworker"));
        assert!(!ctx.eval("workspacePlatform == webworker"));

        ctx.workbench_state = "folder";
        assert!(ctx.eval("workbenchState == folder"));
        ctx.active_editor = Some("workbench.editors.files.textFileEditor");
        assert!(ctx.eval("activeEditor == workbench.editors.files.textFileEditor"));
        ctx.active_editor = Some("WebviewEditor");
        assert!(ctx.eval("activeEditor == WebviewEditor"));

        // Extension setContext overrides the built-in keys.
        ctx.extra
            .insert("activeEditor".into(), serde_json::json!("custom.editor"));
        ctx.extra
            .insert("workbenchState".into(), serde_json::json!("workspace"));
        assert!(ctx.eval("activeEditor == custom.editor"));
        assert!(ctx.eval("workbenchState == workspace"));
    }

    #[test]
    fn active_editor_available_editor_ids_context_key() {
        let mut ctx = KeyContext::default();
        assert!(!ctx.eval("activeEditorAvailableEditorIds"));
        ctx.active_editor_available_editor_ids = "default".into();
        assert!(ctx.eval("activeEditorAvailableEditorIds"));
        assert!(ctx.eval("activeEditorAvailableEditorIds == default"));
        ctx.active_editor_available_editor_ids = "acme.drawio,default".into();
        assert!(ctx.eval("activeEditorAvailableEditorIds =~ /acme\\.drawio,default/"));

        // Extension setContext overrides the built-in key.
        ctx.extra.insert(
            "activeEditorAvailableEditorIds".into(),
            serde_json::json!("custom.editor"),
        );
        assert!(ctx.eval("activeEditorAvailableEditorIds == custom.editor"));
    }

    #[test]
    fn when_evaluator_supports_rich_clauses() {
        let mut ctx = KeyContext {
            editor_text_focus: true,
            resource_language: "python".into(),
            resource_extname: ".py".into(),
            resource_filename: "main.py".into(),
            ..Default::default()
        };
        ctx.extra.insert("myFlag".into(), serde_json::json!(true));
        ctx.extra.insert("myMode".into(), serde_json::json!("dark"));
        assert!(ctx.eval("editorTextFocus && resourceLangId == python"));
        assert!(!ctx.eval("editorTextFocus && resourceLangId == rust"));
        assert!(ctx.eval("resourceExtname == .py || resourceLangId == rust"));
        assert!(ctx.eval("!(resourceLangId == rust) && myFlag"));
        assert!(ctx.eval("myMode == dark"));
        assert!(ctx.eval("myMode != light"));
        assert!(ctx.eval("resourceFilename =~ /\\.py$/"));
        assert!(ctx.eval("resourceFilename =~ /\\.PY$/i"));
        assert!(!ctx.eval("resourceFilename =~ /\\.rs$/"));
        assert!(ctx.eval("resourceFilename !~ /\\.rs$/"));
        assert!(ctx.eval("editorHasSelection == false"));
        assert!(!ctx.eval("!editorTextFocus || missing"));
        assert!(!ctx.eval("myFlag && (resourceExtname == .rs || myMode == light)"));
    }

    #[test]
    fn when_evaluator_supports_lookaround_regexes() {
        let mut ctx = KeyContext::default();
        ctx.extra.insert(
            "webviewItem".into(),
            serde_json::json!("gitlens:branch+ahead+behind+tracking"),
        );
        assert!(ctx.eval(r"webviewItem =~ /gitlens:branch\b(?=.*?\+tracking\b)/"));
        assert!(!ctx.eval(r"webviewItem =~ /gitlens:branch\b(?!.*?\+tracking\b)/"));
        assert!(ctx.eval(r"webviewItem =~ /GITLENS:BRANCH\b(?=.*?\+AHEAD\b)/i"));
        assert!(!ctx.eval(r"webviewItem !~ /gitlens:branch\b(?=.*?\+tracking\b)/"));
        // Malformed and runaway patterns fail closed.
        assert!(!ctx.eval(r"webviewItem =~ /(?=unclosed/"));
        assert!(!ctx.eval(r"webviewItem =~ /(a+)+$/"));
    }

    #[test]
    fn extension_keybindings_load_between_defaults_and_user() {
        let mut km = Keymap::with_defaults();
        let bindings = [ExtensionKeybinding {
            key: "ctrl+alt+k".into(),
            command: "ext.run".into(),
            when: Some("myFlag".into()),
            mac: Some("cmd+alt+k".into()),
            linux: Some("ctrl+alt+l".into()),
            win: Some("ctrl+alt+w".into()),
        }];
        let warnings = km.load_extension_bindings(&bindings);
        assert!(warnings.is_empty(), "{warnings:?}");
        let platform_key = if cfg!(target_os = "macos") {
            "cmd+alt+k"
        } else if cfg!(target_os = "windows") {
            "ctrl+alt+w"
        } else {
            "ctrl+alt+l"
        };
        let chord = Chord::parse(platform_key).unwrap();
        let mut ctx = KeyContext::default();
        // Without the required context the binding is inactive.
        assert_eq!(km.lookup(&[chord.clone()], &ctx), Lookup::None);
        ctx.extra.insert("myFlag".into(), serde_json::json!(true));
        assert_eq!(
            km.lookup(&[chord.clone()], &ctx),
            Lookup::Exact("ext.run".into())
        );
        // Extension bindings win over defaults for the same key in matching contexts.
        let mut km2 = Keymap::with_defaults();
        km2.load_extension_bindings(&[ExtensionKeybinding {
            key: "ctrl+shift+p".into(),
            command: "ext.palette".into(),
            when: Some("myFlag".into()),
            ..Default::default()
        }]);
        let p = Chord::parse("ctrl+shift+p").unwrap();
        assert_eq!(
            km2.lookup(&[p.clone()], &ctx),
            Lookup::Exact("ext.palette".into())
        );
        assert_eq!(
            km2.lookup(&[p], &KeyContext::default()),
            Lookup::Exact("view.command_palette".into())
        );
        // User keybindings still override extension contributions.
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("bucode-keys-ext-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keybindings.json");
        std::fs::write(
            &path,
            format!(r#"[{{ "key": "{platform_key}", "command": "user.cmd" }}]"#),
        )
        .unwrap();
        assert!(km.load_user(&path).is_empty());
        assert_eq!(km.lookup(&[chord], &ctx), Lookup::Exact("user.cmd".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_path_chords_are_focus_scoped() {
        let km = Keymap::with_defaults();
        let non_editor = KeyContext::default();
        let editor = ctx_editor();

        let plain = Chord::parse("ctrl+alt+c").unwrap();
        assert_eq!(
            km.lookup(std::slice::from_ref(&plain), &non_editor),
            Lookup::Exact("explorer.copy_path".into())
        );
        assert_eq!(km.lookup(&[plain], &editor), Lookup::None);

        let editor_seq = parse_sequence("ctrl+k ctrl+alt+c").unwrap();
        assert_eq!(km.lookup(&editor_seq[..1], &editor), Lookup::Prefix);
        assert_eq!(
            km.lookup(&editor_seq, &editor),
            Lookup::Exact("explorer.copy_path".into())
        );
        assert_eq!(km.lookup(&editor_seq, &non_editor), Lookup::None);

        let relative_plain = Chord::parse("ctrl+shift+alt+c").unwrap();
        assert_eq!(
            km.lookup(std::slice::from_ref(&relative_plain), &non_editor),
            Lookup::Exact("explorer.copy_relative_path".into())
        );
        assert_eq!(km.lookup(&[relative_plain], &editor), Lookup::None);

        let relative_editor = parse_sequence("ctrl+k ctrl+shift+alt+c").unwrap();
        assert_eq!(
            km.lookup(&relative_editor, &editor),
            Lookup::Exact("explorer.copy_relative_path".into())
        );
    }

    #[test]
    fn reveal_in_os_chords_are_focus_scoped() {
        let km = Keymap::with_defaults();
        let non_editor = KeyContext::default();
        let editor = ctx_editor();

        let plain = Chord::parse("ctrl+alt+r").unwrap();
        assert_eq!(
            km.lookup(std::slice::from_ref(&plain), &non_editor),
            Lookup::Exact("explorer.reveal_in_os".into())
        );
        assert_eq!(km.lookup(&[plain], &editor), Lookup::None);

        let active = parse_sequence("ctrl+k r").unwrap();
        assert_eq!(
            km.lookup(&active, &editor),
            Lookup::Exact("explorer.reveal_in_os".into())
        );
        assert_eq!(
            km.lookup(&active, &non_editor),
            Lookup::Exact("explorer.reveal_in_os".into())
        );
    }

    #[test]
    fn navigation_history_chords_and_context_keys() {
        let km = Keymap::with_defaults();
        let non_editor = KeyContext::default();
        let editor = ctx_editor();
        for (key, command) in [
            ("ctrl+alt+-", "go.back"),
            ("ctrl+shift+-", "go.forward"),
        ] {
            let chord = Chord::parse(key).unwrap();
            assert_eq!(
                km.lookup(std::slice::from_ref(&chord), &non_editor),
                Lookup::Exact(command.into())
            );
            assert_eq!(
                km.lookup(&[chord], &editor),
                Lookup::Exact(command.into())
            );
        }
        let back = KeyContext {
            can_navigate_back: true,
            ..Default::default()
        };
        assert!(back.eval("canNavigateBack"));
        assert!(!back.eval("canNavigateForward"));
        let both = KeyContext {
            can_navigate_back: true,
            can_navigate_forward: true,
            ..Default::default()
        };
        assert!(both.eval("canNavigateBack && canNavigateForward"));
        assert!(non_editor.eval("!canNavigateBack && !canNavigateForward"));
    }

    #[test]
    fn toggle_word_wrap_chord_and_context_keys() {
        let km = Keymap::with_defaults();
        let chord = Chord::parse("alt+z").unwrap();
        assert_eq!(
            km.lookup(std::slice::from_ref(&chord), &ctx_editor()),
            Lookup::Exact("editor.action.toggleWordWrap".into())
        );
        assert_eq!(km.lookup(&[chord], &KeyContext::default()), Lookup::None);
        let wrap = KeyContext {
            can_toggle_word_wrap: true,
            editor_word_wrap: true,
            ..Default::default()
        };
        assert!(wrap.eval("canToggleWordWrap && editorWordWrap"));
        let off = KeyContext {
            can_toggle_word_wrap: true,
            ..Default::default()
        };
        assert!(off.eval("canToggleWordWrap && !editorWordWrap"));
        assert!(!KeyContext::default().eval("canToggleWordWrap"));
    }

    #[test]
    fn bracket_commands_bindings_and_scopes() {
        let km = Keymap::with_defaults();
        let chord = Chord::parse("ctrl+shift+\\").unwrap();
        assert_eq!(
            km.lookup(&[chord], &ctx_editor()),
            Lookup::Exact("editor.action.jumpToBracket".into())
        );
        assert_eq!(km.display_for("editor.action.jumpToBracket").as_deref(), Some("Ctrl+Shift+\\"));
        assert!(km.display_for("editor.action.selectToBracket").is_none());
    }

    #[test]
    fn problem_navigation_keys_are_bound_in_editor_scope() {
        let km = Keymap::with_defaults();
        let next = Chord::parse("f8").unwrap();
        let prev = Chord::parse("shift+f8").unwrap();
        assert_eq!(
            km.lookup(std::slice::from_ref(&next), &ctx_editor()),
            Lookup::Exact("editor.action.marker.nextInFiles".into())
        );
        assert_eq!(
            km.lookup(&[prev], &ctx_editor()),
            Lookup::Exact("editor.action.marker.prevInFiles".into())
        );
        assert_eq!(
            km.lookup(std::slice::from_ref(&next), &KeyContext::default()),
            Lookup::None
        );
    }

    #[test]
    fn multi_cursor_selection_keys_are_bound_in_editor_scope() {
        let km = Keymap::with_defaults();
        let next = Chord::parse("ctrl+d").unwrap();
        let all = Chord::parse("ctrl+shift+l").unwrap();
        let line_ends = Chord::parse("shift+alt+i").unwrap();
        let cursor_undo = Chord::parse("ctrl+u").unwrap();
        let move_next = parse_sequence("ctrl+k ctrl+d").unwrap();
        assert_eq!(
            km.lookup(std::slice::from_ref(&next), &ctx_editor()),
            Lookup::Exact("editor.action.addSelectionToNextFindMatch".into())
        );
        assert_eq!(
            km.lookup(&move_next, &ctx_editor()),
            Lookup::Exact("editor.action.moveSelectionToNextFindMatch".into())
        );
        assert!(km.display_for("editor.action.addSelectionToPreviousFindMatch").is_none());
        assert!(km.display_for("editor.action.moveSelectionToPreviousFindMatch").is_none());
        assert!(km.display_for("editor.action.focusNextCursor").is_none());
        assert!(km.display_for("editor.action.focusPreviousCursor").is_none());
        assert!(km.display_for("editor.action.addCursorsToBottom").is_none());
        assert!(km.display_for("editor.action.addCursorsToTop").is_none());
        assert_eq!(
            km.lookup(std::slice::from_ref(&all), &ctx_editor()),
            Lookup::Exact("editor.action.selectHighlights".into())
        );
        assert_eq!(
            km.lookup(std::slice::from_ref(&line_ends), &ctx_editor()),
            Lookup::Exact("editor.action.insertCursorAtEndOfEachLineSelected".into())
        );
        assert_eq!(
            km.lookup(std::slice::from_ref(&cursor_undo), &ctx_editor()),
            Lookup::Exact("cursorUndo".into())
        );
        assert!(km.display_for("cursorRedo").is_none());
        assert_eq!(
            km.lookup(&[next], &KeyContext::default()),
            Lookup::None
        );
    }

    #[test]
    fn panel_maximized_context_key() {
        let maximized = KeyContext {
            panel_maximized: true,
            ..Default::default()
        };
        assert!(maximized.eval("panelMaximized"));
        assert!(!KeyContext::default().eval("panelMaximized"));
    }

    #[test]
    fn zen_mode_chord_and_context_key() {
        let km = Keymap::with_defaults();
        let seq = parse_sequence("ctrl+k z").unwrap();
        let ctx = KeyContext::default();
        assert_eq!(km.lookup(&seq[..1], &ctx), Lookup::Prefix);
        assert_eq!(
            km.lookup(&seq, &ctx),
            Lookup::Exact("workbench.action.toggleZenMode".into())
        );
        assert_eq!(
            km.lookup(&seq, &ctx_editor()),
            Lookup::Exact("workbench.action.toggleZenMode".into())
        );
        let zen = KeyContext {
            in_zen_mode: true,
            ..Default::default()
        };
        assert!(zen.eval("inZenMode && zenMode"));
        assert!(!KeyContext::default().eval("inZenMode"));
    }

    #[test]
    fn close_folder_chord_is_bound() {
        let km = Keymap::with_defaults();
        let seq = parse_sequence("ctrl+k f").unwrap();
        let ctx = KeyContext::default();
        assert_eq!(km.lookup(&seq[..1], &ctx), Lookup::Prefix);
        assert_eq!(
            km.lookup(&seq, &ctx),
            Lookup::Exact("workbench.action.closeFolder".into())
        );
        assert_eq!(
            km.lookup(&seq, &ctx_editor()),
            Lookup::Exact("workbench.action.closeFolder".into())
        );
        assert_eq!(
            km.display_for("workbench.action.closeFolder"),
            Some("Ctrl+K F")
        );
    }

    #[test]
    fn default_save_all_chord_is_bound() {
        let km = Keymap::with_defaults();
        let seq = parse_sequence("ctrl+k s").unwrap();
        assert_eq!(seq.len(), 2);
        let ctx = KeyContext::default();
        assert_eq!(
            km.lookup(&seq[..1], &ctx),
            Lookup::Prefix,
            "ctrl+k should be a prefix for save all"
        );
        assert_eq!(
            km.lookup(&seq, &ctx),
            Lookup::Exact("file.save_all".into())
        );
        assert_eq!(km.display_for("file.save_all"), Some("Ctrl+K S"));
    }

    #[test]
    fn folding_commands_have_vscode_bindings() {
        let km = Keymap::with_defaults();
        let ctx = ctx_editor();
        let cases = [
            ("ctrl+shift+[", "editor.fold"),
            ("ctrl+shift+]", "editor.unfold"),
            ("ctrl+k ctrl+[", "editor.fold_recursively"),
            ("ctrl+k ctrl+]", "editor.unfold_recursively"),
            ("ctrl+k ctrl+shift+l", "editor.toggle_fold_recursively"),
            ("ctrl+k ctrl+0", "editor.fold_all"),
            ("ctrl+k ctrl+j", "editor.unfold_all"),
            ("ctrl+k ctrl+-", "editor.fold_all_except"),
            ("ctrl+k ctrl+=", "editor.unfold_all_except"),
            ("ctrl+k ctrl+1", "editor.fold_level_1"),
            ("ctrl+k ctrl+7", "editor.fold_level_7"),
            ("ctrl+k ctrl+,", "editor.create_manual_fold"),
            ("ctrl+k ctrl+.", "editor.remove_manual_folds"),
            ("ctrl+k ctrl+8", "editor.fold_all_marker_regions"),
            ("ctrl+k ctrl+9", "editor.unfold_all_marker_regions"),
            ("ctrl+k ctrl+/", "editor.fold_all_block_comments"),
        ];
        for (chord, command) in cases {
            let seq = parse_sequence(chord).unwrap();
            assert_eq!(
                km.lookup(&seq, &ctx),
                Lookup::Exact(command.into()),
                "binding {chord} -> {command}"
            );
        }
    }

    #[test]
    fn debug_and_task_context_keys_evaluate_when_clauses() {
        let inactive = KeyContext::default();
        assert!(!inactive.eval("inDebugMode"));
        assert!(inactive.eval("!inDebugMode"));
        assert!(inactive.eval("debugState == inactive"));
        assert!(!inactive.eval("debugState == running"));
        assert!(!inactive.eval("debugType"));
        assert!(inactive.eval("!debugType"));
        assert!(inactive.eval("debugType != node"));
        assert!(inactive.eval("shellExecutionSupported"));
        assert!(inactive.eval("processExecutionSupported"));
        assert!(inactive.eval("customExecutionSupported"));
        assert!(inactive.eval(
            "shellExecutionSupported && processExecutionSupported && customExecutionSupported"
        ));
        assert!(!inactive.eval("notebookEditorFocused"));
        assert!(inactive.eval("!notebookEditorFocused"));

        let active = KeyContext {
            in_debug_mode: true,
            debug_state: DebugContextState::Stopped,
            debug_type: Some("node".into()),
            ..Default::default()
        };
        assert!(active.eval("inDebugMode"));
        assert!(active.eval("debugState == stopped"));
        assert!(active.eval("debugState != running"));
        assert!(active.eval("debugState != inactive"));
        assert!(active.eval("debugType == node"));
        assert!(active.eval("debugType != python"));
        assert!(active.eval("debugType =~ /^nod/"));

        for (state, name) in [
            (DebugContextState::Inactive, "inactive"),
            (DebugContextState::Initializing, "initializing"),
            (DebugContextState::Running, "running"),
            (DebugContextState::Stopped, "stopped"),
        ] {
            assert_eq!(state.as_str(), name);
            let ctx = KeyContext {
                debug_state: state,
                ..Default::default()
            };
            assert!(ctx.eval(&format!("debugState == {name}")));
            assert_eq!(
                ctx.eval("inDebugMode"),
                state != DebugContextState::Inactive
            );
        }
    }

    #[test]
    fn set_context_extra_overrides_builtin_debug_and_capability_keys() {
        let mut ctx = KeyContext {
            in_debug_mode: true,
            debug_state: DebugContextState::Running,
            debug_type: Some("node".into()),
            ..Default::default()
        };
        assert!(ctx.eval("inDebugMode && debugType == node"));

        ctx.extra.insert("inDebugMode".into(), serde_json::json!(false));
        ctx.extra.insert("debugState".into(), serde_json::json!("stopped"));
        ctx.extra.insert("debugType".into(), serde_json::json!("python"));
        ctx.extra
            .insert("shellExecutionSupported".into(), serde_json::json!(false));
        ctx.extra
            .insert("notebookEditorFocused".into(), serde_json::json!(true));

        assert!(ctx.eval("!inDebugMode"));
        assert!(ctx.eval("debugState == stopped"));
        assert!(ctx.eval("debugType == python"));
        assert!(ctx.eval("!shellExecutionSupported"));
        assert!(ctx.eval("processExecutionSupported && customExecutionSupported"));
        assert!(ctx.eval("notebookEditorFocused"));
    }

    #[test]
    fn removal_without_when_removes_default_binding_regardless_of_context() {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "bucode-keys-remove-{}-{}",
            std::process::id(),
            n
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keybindings.json");
        std::fs::write(
            &path,
            r#"[{ "key": "ctrl+shift+z", "command": "-edit.redo" }]"#,
        )
        .unwrap();
        let mut km = Keymap::with_defaults();
        assert!(km.load_user(&path).is_empty());
        let chord = Chord::parse("ctrl+shift+z").unwrap();
        assert_ne!(
            km.lookup(&[chord], &ctx_editor()),
            Lookup::Exact("edit.redo".into())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_user_keybinding_replaces_command_and_removal_marker() {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "bucode-keys-write-{}-{}",
            std::process::id(),
            n
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("User").join("keybindings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"[
  { "key": "ctrl+alt+s", "command": "file.save", "when": "editorTextFocus" },
  { "key": "ctrl+shift+p", "command": "file.save" },
  { "key": "ctrl+shift+p", "command": "-file.save" },
  { "key": "ctrl+shift+p", "command": "file.save_all" }
]"#,
        )
        .unwrap();

        write_user_keybinding(&path, "ctrl+k ctrl+s", "file.save", None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        let items = value.as_array().unwrap();
        assert_eq!(items.len(), 2, "{text}");
        assert_eq!(items[0]["command"], "file.save_all");
        assert_eq!(items[1]["key"], "ctrl+k ctrl+s");
        assert_eq!(items[1]["command"], "file.save");
        assert!(items[1].get("when").is_none());

        // Removing the override leaves unrelated entries untouched.
        remove_user_keybinding(&path, "file.save").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value.as_array().unwrap().len(), 1);
        assert_eq!(value[0]["command"], "file.save_all");

        // Invalid key and malformed files are rejected without rewriting.
        assert!(write_user_keybinding(&path, "ctrl+space+", "file.save", None).is_err());
        std::fs::write(&path, "not json").unwrap();
        assert!(write_user_keybinding(&path, "ctrl+k ctrl+s", "file.save", None).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
