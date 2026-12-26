//! Keybindings: default shortcuts from the command table plus a VS Code-style
//! `keybindings.json` overlay.
//!
//! Format: `[{ "key": "ctrl+shift+p", "command": "view.command_palette",
//! "when": "editorTextFocus" }]`. `key` can be a chord sequence separated by
//! spaces ("ctrl+k ctrl+s"). A command prefixed with `-` removes a default.
//! `when` supports `&&`-separated context keys and `!` negation.

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

use super::commands::COMMANDS;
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

impl Chord {
    pub fn parse(text: &str) -> Option<Chord> {
        let mut key = String::new();
        let (mut ctrl, mut shift, mut alt) = (false, false, false);
        for part in text.split('+') {
            let part = part.trim();
            if part.is_empty() {
                // "+" key itself: treat an empty leading/trailing split as the plus key.
                key = "+".to_string();
                continue;
            }
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "shift" => shift = true,
                "alt" | "option" => alt = true,
                "cmd" | "meta" | "super" | "win" => alt = true, // no Super distinction yet
                other => key = normalize_key(other),
            }
        }
        if key.is_empty() {
            return None;
        }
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

/// Key state used by `when` clauses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyContext {
    pub editor_text_focus: bool,
    pub find_input_focus: bool,
    pub search_focus: bool,
    pub explorer_focus: bool,
    pub palette_focus: bool,
    pub terminal_focus: bool,
    pub panel_focus: bool,
}

impl KeyContext {
    pub fn eval(&self, when: &str) -> bool {
        for clause in when.split("&&") {
            let clause = clause.trim();
            if clause.is_empty() {
                continue;
            }
            let (negate, name) = match clause.strip_prefix('!') {
                Some(rest) => (true, rest.trim()),
                None => (false, clause),
            };
            let value = match name {
                "editorTextFocus" => self.editor_text_focus,
                "findInputFocus" => self.find_input_focus,
                "searchInputFocus" => self.search_focus,
                "explorerFocus" => self.explorer_focus,
                "paletteFocus" => self.palette_focus,
                "terminalFocus" => self.terminal_focus,
                "panelFocus" => self.panel_focus,
                "focus" if !negate => true,
                _ => false,
            };
            if value == negate {
                return false;
            }
        }
        true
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
        // Editor-editing commands only fire when the editor has focus; file and
        // view commands are global.
        let when = if cmd.id.starts_with("edit.undo")
            || cmd.id.starts_with("edit.redo")
            || cmd.id.starts_with("editor.")
            || cmd.id == "edit.cut"
            || cmd.id == "edit.copy"
            || cmd.id == "edit.paste"
            || cmd.id == "edit.toggle_comment"
            || cmd.id == "edit.duplicate_line_down"
            || cmd.id == "edit.duplicate_line_up"
            || cmd.id == "edit.move_line_up"
            || cmd.id == "edit.move_line_down"
            || cmd.id == "selection.select_all"
            || cmd.id == "go.line_start"
            || cmd.id == "go.line_end"
            || cmd.id == "go.definition"
            || cmd.id == "go.symbol"
            || cmd.id == "go.workspace_symbol"
            || cmd.id == "go.references"
            || cmd.id == "go.bracket"
            || cmd.id == "view.toggle_word_wrap"
        {
            Some("editorTextFocus".to_string())
        } else if cmd.id == "edit.find" {
            Some("!findInputFocus".to_string())
        } else if cmd.id == "view.next_problem" || cmd.id == "view.prev_problem" {
            Some("!terminalFocus".to_string())
        } else if cmd.id == "debug.toggle_breakpoint" {
            Some("editorTextFocus".to_string())
        } else if cmd.id.starts_with("debug.") {
            Some("!terminalFocus".to_string())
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
    ] {
        if let Some(keys) = parse_sequence(key) {
            // Do not duplicate a command+keys pair already present.
            if out.iter().any(|b| b.keys == keys && b.command == command) {
                continue;
            }
            // Later defaults override earlier ones for the same key sequence.
            out.retain(|b| b.keys != keys);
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
    let chords: Vec<Chord> = text.split_whitespace().filter_map(Chord::parse).collect();
    if chords.is_empty() {
        None
    } else {
        Some(chords)
    }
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
        let text = match std::fs::read_to_string(path) {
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
                self.bindings
                    .retain(|b| !(b.keys == keys && b.command == removed && b.when.as_deref() == raw.when.as_deref()));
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

    pub fn bindings(&self) -> &[Keybinding] {
        &self.bindings
    }

    pub fn display_for(&self, command: &str) -> Option<&str> {
        self.labels.get(command).map(String::as_str)
    }

    /// Look up a chord sequence in the given context.
    pub fn lookup(&self, keys: &[Chord], ctx: &KeyContext) -> Lookup {
        let mut prefix = false;
        for b in &self.bindings {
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
    fn default_keymap_binds_editor_and_lsp_parity_commands() {
        let km = Keymap::with_defaults();
        let editor = ctx_editor();
        for (chord, command) in [
            ("f2", "editor.rename"),
            ("ctrl+.", "editor.code_action"),
            ("shift+alt+down", "edit.duplicate_line_down"),
            ("shift+alt+up", "edit.duplicate_line_up"),
            ("alt+up", "edit.move_line_up"),
            ("alt+down", "edit.move_line_down"),
            ("alt+z", "view.toggle_word_wrap"),
            ("ctrl+t", "go.workspace_symbol"),
            ("shift+f12", "go.references"),
            ("ctrl+shift+\\", "go.bracket"),
        ] {
            let c = Chord::parse(chord).unwrap();
            assert_eq!(
                km.lookup(&[c], &editor),
                Lookup::Exact(command.into()),
                "{chord} should bind {command}"
            );
        }
        // Editor-scoped bindings do not fire without editor focus.
        let f2 = Chord::parse("f2").unwrap();
        assert_eq!(km.lookup(&[f2], &KeyContext::default()), Lookup::None);
        // Problem navigation is global except in the terminal.
        for (chord, command) in [("f8", "view.next_problem"), ("shift+f8", "view.prev_problem")] {
            let c = Chord::parse(chord).unwrap();
            assert_eq!(
                km.lookup(&[c.clone()], &KeyContext::default()),
                Lookup::Exact(command.into()),
                "{chord} should bind {command}"
            );
            let term = KeyContext {
                terminal_focus: true,
                ..Default::default()
            };
            assert_eq!(km.lookup(&[c], &term), Lookup::None);
        }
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
}
