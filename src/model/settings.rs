//! User settings: VS Code-style dotted keys in JSONC, merged from the user
//! config dir, the workspace's `.vscode/settings.json` and bucode's own
//! `<workspace>/.bucode/settings.json` (highest priority).
//!
//! The config dir is `$BUCODE_CONFIG_DIR`, else `$XDG_CONFIG_HOME/bucode`,
//! else `~/.config/bucode`. User settings live in `<config>/User/settings.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    Dark,
    Light,
    HighContrast,
}

impl Theme {
    pub fn from_name(name: &str) -> Theme {
        match name.trim().to_ascii_lowercase().as_str() {
            "light" | "light modern" | "light+" | "default light+" => Theme::Light,
            "hc" | "high contrast" | "highcontrast" | "default high contrast" => {
                Theme::HighContrast
            }
            _ => Theme::Dark,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Theme::Dark => "Dark Modern",
            Theme::Light => "Light Modern",
            Theme::HighContrast => "High Contrast",
        }
    }

    pub fn css_class(self) -> &'static str {
        match self {
            Theme::Dark => "dark",
            Theme::Light => "light",
            Theme::HighContrast => "hc",
        }
    }

    pub const ALL: [Theme; 3] = [Theme::Dark, Theme::Light, Theme::HighContrast];
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Base theme class (dark / light / high contrast).
    pub theme: Theme,
    /// Selected color theme name/id (built-in or extension-contributed).
    pub color_theme: String,
    /// Selected icon theme id/label (`workbench.iconTheme`).
    pub icon_theme: String,
    /// `editor.wordWrap`: render long lines folded to the viewport width.
    pub word_wrap: bool,
    /// `editor.minimap.enabled`: draw the minimap column.
    pub minimap: bool,
    /// `editor.lineNumbers`: show the gutter.
    pub line_numbers: bool,
    /// `breadcrumbs.enabled`: show the breadcrumb row.
    pub breadcrumbs: bool,
    /// `files.autoSave`: "off" | "afterDelay" | "onFocusChange".
    pub auto_save: String,
    /// `files.autoSaveDelay` in milliseconds.
    pub auto_save_delay_ms: u64,
    /// `editor.formatOnSave`: ask the language server to format before saving.
    pub format_on_save: bool,
    /// Extra names ignored by the file tree and search (`bucode.filesExclude`,
    /// or string keys of VS Code's `files.exclude` map).
    pub files_exclude: Vec<String>,
    /// Extra names ignored by workspace search (`bucode.searchExclude`, or
    /// VS Code's `search.exclude` map).
    pub search_exclude: Vec<String>,
    /// Shell used by the integrated terminal (`bucode.terminalShell`).
    pub terminal_shell: Option<String>,
    /// Language id -> server command (`bucode.lspServers`), e.g.
    /// `{"rust": ["rust-analyzer"]}`. Empty means auto-detect.
    pub lsp_servers: BTreeMap<String, Vec<String>>,
    /// Debugger type -> adapter command (`bucode.debugAdapters`), e.g.
    /// `{"lldb": ["lldb-dap"]}`. Empty uses `debugAdapterCommand` in
    /// launch.json, then PATH auto-detection.
    pub debug_adapters: BTreeMap<String, Vec<String>>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: Theme::Dark,
            color_theme: Theme::Dark.name().to_string(),
            icon_theme: "Bucode Classic".to_string(),
            word_wrap: false,
            minimap: true,
            line_numbers: true,
            breadcrumbs: true,
            auto_save: "off".to_string(),
            auto_save_delay_ms: 1000,
            format_on_save: false,
            files_exclude: Vec::new(),
            search_exclude: Vec::new(),
            terminal_shell: None,
            lsp_servers: BTreeMap::new(),
            debug_adapters: BTreeMap::new(),
        }
    }
}

pub fn config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("BUCODE_CONFIG_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("bucode");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".config").join("bucode");
        }
    }
    PathBuf::from(".bucode")
}

pub fn user_settings_path(config: &Path) -> PathBuf {
    config.join("User").join("settings.json")
}

pub fn user_keybindings_path(config: &Path) -> PathBuf {
    config.join("User").join("keybindings.json")
}

pub fn workspace_settings_path(root: &Path) -> PathBuf {
    root.join(".bucode").join("settings.json")
}

/// Settings layers in increasing priority: user, `.vscode/settings.json`,
/// `.bucode/settings.json`.
pub fn settings_layers(config: &Path, root: Option<&Path>) -> Vec<PathBuf> {
    let mut layers = vec![user_settings_path(config)];
    if let Some(root) = root {
        layers.push(root.join(".vscode").join("settings.json"));
        layers.push(workspace_settings_path(root));
    }
    layers
}

/// Strip `//` and `/* */` comments and trailing commas (JSONC), preserving
/// newlines so parse error positions still make sense.
pub fn strip_jsonc(input: &str) -> String {
    let mut no_comments = String::with_capacity(input.len());
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    let mut in_string = false;
    let mut escape = false;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            no_comments.push(c);
            if escape {
                escape = false;
            } else if c == '\\' {
                escape = true;
            } else if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            no_comments.push(c);
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                if chars[i] == '\n' {
                    no_comments.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        no_comments.push(c);
        i += 1;
    }
    // Remove trailing commas before } or ].
    let chars: Vec<char> = no_comments.chars().collect();
    let mut out = String::with_capacity(no_comments.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                i += 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Parse JSONC into a value; empty input is `{}`.
pub fn parse_jsonc(input: &str) -> Result<Value, String> {
    let stripped = strip_jsonc(input);
    if stripped.trim().is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_str(&stripped).map_err(|e| format!("{e}"))
}

fn merge_values(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                match a.get_mut(k) {
                    Some(slot) => merge_values(slot, v),
                    None => {
                        a.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (base, overlay) => *base = overlay.clone(),
    }
}

/// Raw merged settings JSON (user + workspace), for consumers like the
/// extension host's `workspace.getConfiguration`.
pub fn raw_settings(config: &Path, root: Option<&Path>) -> Value {
    let mut merged = Value::Object(Map::new());
    for path in settings_layers(config, root) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(value) = parse_jsonc(&text) {
                merge_values(&mut merged, &value);
            }
        }
    }
    merged
}

impl Settings {
    /// Load settings for a workspace: user settings overlaid with
    /// `<root>/.vscode/settings.json` and `<root>/.bucode/settings.json`.
    /// Returns warnings for unreadable files.
    pub fn load(config: &Path, root: Option<&Path>) -> (Settings, Vec<String>) {
        let mut merged = Value::Object(Map::new());
        let mut warnings = Vec::new();
        let layers = settings_layers(config, root);
        for path in layers {
            match std::fs::read_to_string(&path) {
                Ok(text) => match parse_jsonc(&text) {
                    Ok(value) => merge_values(&mut merged, &value),
                    Err(e) => warnings.push(format!("{}: {e}", path.display())),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warnings.push(format!("{}: {e}", path.display())),
            }
        }
        (Settings::from_value(&merged, &mut warnings), warnings)
    }

    fn lookup<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
        let obj = v.as_object()?;
        for key in keys {
            if let Some(found) = obj.get(*key) {
                return Some(found);
            }
        }
        None
    }

    pub fn from_value(v: &Value, warnings: &mut Vec<String>) -> Settings {
        let mut s = Settings::default();
        if let Some(val) = Self::lookup(v, &["workbench.colorTheme", "theme"]) {
            match val.as_str() {
                Some(name) => {
                    let name = name.trim();
                    s.theme = crate::model::theme::builtin_theme_kind(name)
                        .unwrap_or_else(|| Theme::from_name(name));
                    s.color_theme = if name.is_empty() {
                        s.theme.name().to_string()
                    } else {
                        name.to_string()
                    };
                }
                None => warnings.push("workbench.colorTheme: expected a string".into()),
            }
        }
        if let Some(val) = Self::lookup(v, &["workbench.iconTheme"]) {
            match val.as_str() {
                Some(name) => {
                    let name = name.trim();
                    if !name.is_empty() {
                        s.icon_theme = name.to_string();
                    }
                }
                None => warnings.push("workbench.iconTheme: expected a string".into()),
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.wordWrap", "wordWrap", "word_wrap"]) {
            s.word_wrap = match val {
                Value::Bool(b) => *b,
                Value::String(t) => !matches!(t.as_str(), "off" | "false" | "no"),
                _ => {
                    warnings.push("editor.wordWrap: expected \"on\"/\"off\" or bool".into());
                    s.word_wrap
                }
            };
        }
        if let Some(val) = Self::lookup(v, &["editor.minimap.enabled", "minimap"]) {
            if let Some(b) = val.as_bool() {
                s.minimap = b;
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.lineNumbers", "lineNumbers", "line_numbers"]) {
            s.line_numbers = match val {
                Value::Bool(b) => *b,
                Value::String(t) => t != "off",
                _ => s.line_numbers,
            };
        }
        if let Some(val) = Self::lookup(v, &["breadcrumbs.enabled", "breadcrumbs"]) {
            if let Some(b) = val.as_bool() {
                s.breadcrumbs = b;
            }
        }
        if let Some(val) = Self::lookup(v, &["files.autoSave", "autoSave", "auto_save"]) {
            if let Some(t) = val.as_str() {
                s.auto_save = t.to_string();
            }
        }
        if let Some(val) = Self::lookup(v, &["files.autoSaveDelay", "autoSaveDelay"]) {
            if let Some(n) = val.as_u64() {
                s.auto_save_delay_ms = n.max(100);
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.formatOnSave", "formatOnSave"]) {
            if let Some(b) = val.as_bool() {
                s.format_on_save = b;
            }
        }
        if let Some(val) = Self::lookup(v, &["bucode.filesExclude", "files.exclude"]) {
            s.files_exclude = string_list(val);
        }
        if let Some(val) = Self::lookup(v, &["bucode.searchExclude", "search.exclude"]) {
            s.search_exclude = string_list(val);
        }
        if let Some(val) = Self::lookup(v, &["bucode.terminalShell", "terminal.integrated.shell"]) {
            if let Some(t) = val.as_str() {
                if !t.trim().is_empty() {
                    s.terminal_shell = Some(t.trim().to_string());
                }
            }
        }
        if let Some(val) = Self::lookup(v, &["bucode.lspServers", "lspServers"]) {
            if let Some(obj) = val.as_object() {
                for (lang, cmd) in obj {
                    let parts: Vec<String> = match cmd {
                        Value::String(s) => vec![s.clone()],
                        Value::Array(items) => items
                            .iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect(),
                        _ => Vec::new(),
                    };
                    if !parts.is_empty() {
                        s.lsp_servers.insert(lang.clone(), parts);
                    }
                }
            }
        }
        if let Some(val) = Self::lookup(v, &["bucode.debugAdapters", "debugAdapters"]) {
            if let Some(obj) = val.as_object() {
                for (debug_type, cmd) in obj {
                    let parts: Vec<String> = match cmd {
                        Value::String(s) => vec![s.clone()],
                        Value::Array(items) => items
                            .iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect(),
                        _ => Vec::new(),
                    };
                    if !parts.is_empty() {
                        s.debug_adapters.insert(debug_type.clone(), parts);
                    }
                }
            }
        }
        s
    }
}

/// A list of strings, or a VS Code style `{ "pattern": true }` object.
fn string_list(v: &Value) -> Vec<String> {
    match v {
        Value::Array(items) => items
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect(),
        Value::Object(map) => map
            .iter()
            .filter(|(_, flag)| flag.as_bool().unwrap_or(true))
            .map(|(k, _)| k.clone())
            .collect(),
        _ => Vec::new(),
    }
}

/// Merge one setting into a settings.json file (creating it if needed),
/// keeping all other keys. Returns a warning on malformed existing JSON.
pub fn write_setting_file(path: &Path, key: &str, value: Value) -> Result<(), String> {
    let mut root = {
        match std::fs::read_to_string(path) {
            Ok(text) => parse_jsonc(&text).unwrap_or_else(|_| Value::Object(Map::new())),
            Err(_) => Value::Object(Map::new()),
        }
    };
    if !root.is_object() {
        root = Value::Object(Map::new());
    }
    if let Some(obj) = root.as_object_mut() {
        obj.insert(key.to_string(), value);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let pretty = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    std::fs::write(path, format!("{pretty}\n")).map_err(|e| e.to_string())
}

/// Merge one setting into the user's `settings.json`.
pub fn write_user_setting(config: &Path, key: &str, value: Value) -> Result<(), String> {
    write_setting_file(&user_settings_path(config), key, value)
}

/// Merge one setting into the workspace's `.bucode/settings.json`.
pub fn write_workspace_setting(root: &Path, key: &str, value: Value) -> Result<(), String> {
    write_setting_file(&workspace_settings_path(root), key, value)
}

/// Remove one setting from a settings.json file. Missing files/keys are a
/// no-op; malformed existing JSON is replaced with an empty object.
pub fn delete_setting_file(path: &Path, key: &str) -> Result<(), String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let mut root = parse_jsonc(&text).unwrap_or_else(|_| Value::Object(Map::new()));
    if !root.is_object() {
        root = Value::Object(Map::new());
    }
    if let Some(obj) = root.as_object_mut() {
        let removed_flat = obj.remove(key).is_some();
        if !removed_flat && key.contains('.') {
            let parts: Vec<&str> = key.split('.').collect();
            remove_nested_key(obj, &parts);
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let pretty = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    std::fs::write(path, format!("{pretty}\n")).map_err(|e| e.to_string())
}

fn remove_nested_key(map: &mut Map<String, Value>, parts: &[&str]) -> bool {
    if parts.is_empty() {
        return false;
    }
    if parts.len() == 1 {
        return map.remove(parts[0]).is_some();
    }
    let Some(child) = map.get_mut(parts[0]).and_then(Value::as_object_mut) else {
        return false;
    };
    let removed = remove_nested_key(child, &parts[1..]);
    if child.is_empty() {
        map.remove(parts[0]);
    }
    removed
}

/// Remove one setting from the user's `settings.json`.
pub fn delete_user_setting(config: &Path, key: &str) -> Result<(), String> {
    delete_setting_file(&user_settings_path(config), key)
}

/// Remove one setting from the workspace's `.bucode/settings.json`.
pub fn delete_workspace_setting(root: &Path, key: &str) -> Result<(), String> {
    delete_setting_file(&workspace_settings_path(root), key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "bucode-settings-{}-{}-{}",
            name,
            std::process::id(),
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn strips_comments_and_trailing_commas() {
        let input = r#"{
            // line comment
            "a": "x // not a comment",
            /* block
               comment */
            "b": [1, 2,],
        }"#;
        let v = parse_jsonc(input).unwrap();
        assert_eq!(v["a"], "x // not a comment");
        assert_eq!(v["b"][1], 2);
    }

    #[test]
    fn loads_vscode_style_keys() {
        let cfg = temp_dir("cfg");
        let root = temp_dir("ws");
        std::fs::create_dir_all(cfg.join("User")).unwrap();
        std::fs::create_dir_all(root.join(".vscode")).unwrap();
        std::fs::write(
            cfg.join("User/settings.json"),
            r#"{
                // user layer
                "workbench.colorTheme": "Light Modern",
                "editor.wordWrap": "on",
                "files.autoSave": "afterDelay",
                "files.autoSaveDelay": 250,
                "files.exclude": { "*.log": true, "keep": false },
                "bucode.lspServers": { "rust": ["rust-analyzer"] },
                "bucode.terminalShell": "/bin/bash",
                "bucode.debugAdapters": { "mock": ["python3", "adapter.py"] },
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.join(".vscode/settings.json"),
            r#"{ "editor.wordWrap": "off", "editor.formatOnSave": true, "search.exclude": ["*.lock"] }"#,
        )
        .unwrap();
        let (s, warnings) = Settings::load(&cfg, Some(&root));
        assert!(warnings.is_empty(), "{warnings:?}");
        // Workspace overrides the user layer.
        assert!(!s.word_wrap);
        assert!(s.format_on_save);
        assert_eq!(s.theme, Theme::Light);
        assert_eq!(s.auto_save, "afterDelay");
        assert_eq!(s.auto_save_delay_ms, 250);
        assert_eq!(s.files_exclude, vec!["*.log".to_string()]);
        assert_eq!(s.search_exclude, vec!["*.lock".to_string()]);
        assert_eq!(s.lsp_servers["rust"], vec!["rust-analyzer".to_string()]);
        assert_eq!(s.terminal_shell.as_deref(), Some("/bin/bash"));
        assert_eq!(
            s.debug_adapters["mock"],
            vec!["python3".to_string(), "adapter.py".to_string()]
        );
        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_user_setting_merges_existing_object() {
        let cfg = temp_dir("write");
        std::fs::create_dir_all(cfg.join("User")).unwrap();
        std::fs::write(
            cfg.join("User/settings.json"),
            "{\n  // keep me\n  \"editor.wordWrap\": \"on\",\n}\n",
        )
        .unwrap();
        write_user_setting(
            &cfg,
            "workbench.colorTheme",
            Value::String("Light Modern".into()),
        )
        .unwrap();
        let (s, w) = Settings::load(&cfg, None);
        assert!(w.is_empty(), "{w:?}");
        assert!(s.word_wrap);
        assert_eq!(s.theme, Theme::Light);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn delete_setting_removes_flat_and_nested_keys() {
        let cfg = temp_dir("delete");
        std::fs::create_dir_all(cfg.join("User")).unwrap();
        let path = user_settings_path(&cfg);
        std::fs::write(
            &path,
            r#"{ "editor.wordWrap": "on", "sample": { "nested": 1, "keep": 2 } }"#,
        )
        .unwrap();
        delete_user_setting(&cfg, "editor.wordWrap").unwrap();
        delete_user_setting(&cfg, "sample.nested").unwrap();
        // Removing a missing key is a no-op and must not fail.
        delete_user_setting(&cfg, "sample.missing").unwrap();
        let root = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root.get("editor.wordWrap").is_none());
        assert_eq!(root["sample"]["keep"], 2);
        assert!(root["sample"].get("nested").is_none());
        let _ = std::fs::remove_dir_all(&cfg);
    }
}
