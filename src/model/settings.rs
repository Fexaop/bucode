//! User settings: VS Code-style dotted keys in JSONC, merged from the user
//! config dir, the workspace's `.vscode/settings.json` and bucode's own
//! `<workspace>/.bucode/settings.json` (highest priority).
//!
//! The config dir is `$BUCODE_CONFIG_DIR`, else `$XDG_CONFIG_HOME/bucode`,
//! else `~/.config/bucode`. User settings live in `<config>/User/settings.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::model::workspace::IncrementalNaming;

const MAX_SETTINGS_BYTES: u64 = 4 * 1024 * 1024;
const MAX_AUTO_SAVE_DELAY_MS: u64 = 3_600_000;

/// Read a settings file without following unbounded input: reject non-regular
/// files and cap the size so a huge workspace settings file cannot exhaust
/// memory. Symlinks are followed for reads (user configs often are dotfiles),
/// but writes reject symlinks explicitly.
fn read_settings_text(path: &Path) -> std::io::Result<String> {
    use std::io::Read;

    let file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "settings path is not a regular file",
        ));
    }
    if meta.len() > MAX_SETTINGS_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("settings file exceeds {MAX_SETTINGS_BYTES} bytes"),
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_SETTINGS_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_SETTINGS_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("settings file exceeds {MAX_SETTINGS_BYTES} bytes"),
        ));
    }
    String::from_utf8(bytes).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("settings file is not valid UTF-8: {e}"),
        )
    })
}

/// Refuse to write or delete through a symlink or other non-regular file;
/// workspace settings live in a repository-controlled path.
fn ensure_regular_or_missing(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{}: refusing symlinked settings file",
            path.display()
        )),
        Ok(meta) if !meta.file_type().is_file() => Err(format!(
            "{}: settings path is not a regular file",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn ensure_workspace_settings_dir(root: &Path) -> Result<(), String> {
    let dir = root.join(".bucode");
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{}: refusing symlinked workspace settings directory",
            dir.display()
        )),
        Ok(meta) if !meta.file_type().is_dir() => Err(format!(
            "{}: workspace settings path is not a directory",
            dir.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", dir.display())),
    }
}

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

/// One integrated terminal profile from
/// `terminal.integrated.profiles.<platform>`. A profile with no explicit
/// `path` inherits the configured/default shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalProfile {
    pub name: String,
    pub path: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
}

impl TerminalProfile {
    /// Short path/program description for pickers and settings rows.
    pub fn description(&self) -> String {
        self.path.clone().unwrap_or_else(|| "$SHELL".to_string())
    }
}

/// VS Code platform suffix used by terminal profile/default-profile keys.
pub fn terminal_platform_suffix() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    }
}

/// Canonical key for the current platform's terminal profile map.
pub fn terminal_profiles_setting_key() -> &'static str {
    match terminal_platform_suffix() {
        "windows" => "terminal.integrated.profiles.windows",
        "osx" => "terminal.integrated.profiles.osx",
        _ => "terminal.integrated.profiles.linux",
    }
}

/// Canonical key for the current platform's default terminal profile.
pub fn terminal_default_profile_setting_key() -> &'static str {
    match terminal_platform_suffix() {
        "windows" => "terminal.integrated.defaultProfile.windows",
        "osx" => "terminal.integrated.defaultProfile.osx",
        _ => "terminal.integrated.defaultProfile.linux",
    }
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
    /// `workbench.statusBar.visible`: show the bottom status bar.
    pub status_bar_visible: bool,
    /// `workbench.activityBar.visible` (or `workbench.activityBar.location`
    /// not equal to `"hidden"`): show the left activity bar.
    pub activity_bar_visible: bool,
    /// `window.menuBarVisibility`: "classic" | "visible" | "compact" |
    /// "hidden" | "toggle".
    pub menu_bar_visibility: String,
    /// `files.autoSave`: "off" | "afterDelay" | "onFocusChange".
    pub auto_save: String,
    /// `files.autoSaveDelay` in milliseconds.
    pub auto_save_delay_ms: u64,
    /// `editor.formatOnSave`: ask the language server to format before saving.
    pub format_on_save: bool,
    /// `files.trimTrailingWhitespace`: trim spaces and tabs before saving.
    pub trim_trailing_whitespace: bool,
    /// `files.trimTrailingWhitespaceInRegexAndStrings`: trim trailing
    /// whitespace inside multiline strings and regexes on save and by the
    /// Trim Trailing Whitespace command.
    pub trim_trailing_whitespace_in_regex_and_strings: bool,
    /// `files.trimFinalNewlines`: remove trailing blank lines on save.
    pub trim_final_newlines: bool,
    /// `files.insertFinalNewline`: ensure saved files end with a newline.
    pub insert_final_newline: bool,
    /// Extra names ignored by the file tree and search (`bucode.filesExclude`,
    /// or string keys of VS Code's `files.exclude` map).
    pub files_exclude: Vec<String>,
    /// Extra names ignored by workspace search (`bucode.searchExclude`, or
    /// VS Code's `search.exclude` map).
    pub search_exclude: Vec<String>,
    /// `explorer.incrementalNaming`: collision strategy for pasted Explorer
    /// entries (`simple`, `smart`, or `disabled`).
    pub explorer_incremental_naming: IncrementalNaming,
    /// Shell used by the integrated terminal (`bucode.terminalShell`).
    pub terminal_shell: Option<String>,
    /// Terminal profiles configured for the current platform
    /// (`terminal.integrated.profiles.<platform>`).
    pub terminal_profiles: BTreeMap<String, TerminalProfile>,
    /// Configured default terminal profile name for the current platform.
    pub terminal_default_profile: Option<String>,
    /// Language id -> server command (`bucode.lspServers`), e.g.
    /// `{"rust": ["rust-analyzer"]}`. Empty means auto-detect.
    pub lsp_servers: BTreeMap<String, Vec<String>>,
    /// Debugger type -> adapter command (`bucode.debugAdapters`), e.g.
    /// `{"lldb": ["lldb-dap"]}`. Empty uses `debugAdapterCommand` in
    /// launch.json, then PATH auto-detection.
    pub debug_adapters: BTreeMap<String, Vec<String>>,
    /// Language-id -> canonical setting key -> raw override value from
    /// `"[rust]": { ... }` and combined `"[javascript][typescript]"` blocks.
    pub language_overrides: BTreeMap<String, BTreeMap<String, Value>>,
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
            status_bar_visible: true,
            activity_bar_visible: true,
            menu_bar_visibility: "classic".to_string(),
            auto_save: "off".to_string(),
            auto_save_delay_ms: 1000,
            format_on_save: false,
            trim_trailing_whitespace: false,
            trim_trailing_whitespace_in_regex_and_strings: true,
            trim_final_newlines: false,
            insert_final_newline: false,
            files_exclude: Vec::new(),
            search_exclude: Vec::new(),
            explorer_incremental_naming: IncrementalNaming::Simple,
            terminal_shell: None,
            terminal_profiles: BTreeMap::new(),
            terminal_default_profile: None,
            lsp_servers: BTreeMap::new(),
            debug_adapters: BTreeMap::new(),
            language_overrides: BTreeMap::new(),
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

/// JSONC parse options: comments and trailing commas are allowed, while the
/// rest of JSON stays strict (matching what serde_json accepted previously).
pub(crate) fn jsonc_parse_options() -> jsonc_parser::ParseOptions {
    jsonc_parser::ParseOptions {
        allow_comments: true,
        allow_loose_object_property_names: false,
        allow_trailing_commas: true,
        allow_missing_commas: false,
        allow_single_quoted_strings: false,
        allow_hexadecimal_numbers: false,
        allow_unary_plus_numbers: false,
        allow_bare_decimal_point_numbers: false,
        allow_non_finite_numbers: false,
        allow_extended_string_escapes: false,
    }
}

/// Parse JSONC into a value, returning `None` for empty/comment-only input.
pub(crate) fn parse_jsonc_ast(input: &str) -> Result<Option<Value>, String> {
    let parsed = jsonc_parser::parse_to_ast(
        input,
        &jsonc_parser::CollectOptions::default(),
        &jsonc_parse_options(),
    )
    .map_err(|e| e.to_string())?;
    Ok(parsed.value.map(Value::from))
}

/// Parse JSONC into a value; empty input is `{}`.
pub fn parse_jsonc(input: &str) -> Result<Value, String> {
    Ok(parse_jsonc_ast(input)?.unwrap_or_else(|| Value::Object(Map::new())))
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
/// Whether the user explicitly opted into loading extensions bundled inside
/// the opened workspace. Only the user-level settings file is consulted so a
/// repository cannot trust itself through `.vscode/settings.json` or
/// `.bucode/settings.json`. Defaults to false because workspace extension
/// folders execute untrusted repository code.
pub fn trust_workspace_local_extensions(config: &Path) -> bool {
    let path = user_settings_path(config);
    let Ok(text) = read_settings_text(&path) else {
        return false;
    };
    let Ok(value) = parse_jsonc(&text) else {
        return false;
    };
    value
        .get("bucode.extensions.trustWorkspaceLocal")
        .and_then(Value::as_bool)
        == Some(true)
}

pub fn raw_settings(config: &Path, root: Option<&Path>) -> Value {
    let mut merged = Value::Object(Map::new());
    for path in settings_layers(config, root) {
        if let Ok(text) = read_settings_text(&path) {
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
            match read_settings_text(&path) {
                Ok(text) => match parse_jsonc(&text) {
                    Ok(mut value) => {
                        // Normalize alias keys per layer so a higher-priority
                        // layer wins regardless of which alias spelling it used.
                        normalize_alias_keys(&mut value);
                        merge_values(&mut merged, &value);
                    }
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
        s.apply_value(v, warnings);
        s.collect_language_overrides(v);
        s
    }

    /// Extract VS Code language-specific override blocks (`"[rust]": {...}`,
    /// `"[javascript][typescript]": {...}`) from a raw settings object.
    fn collect_language_overrides(&mut self, v: &Value) {
        let Some(obj) = v.as_object() else {
            return;
        };
        for (selector, raw) in obj {
            let Some(languages) = parse_language_selector(selector) else {
                continue;
            };
            let Some(overrides) = raw.as_object() else {
                continue;
            };
            // Iterate the declared key groups in precedence order so an
            // explicit canonical spelling always wins over a stale alias,
            // regardless of JSON object iteration order.
            for &(canonical, group) in SETTING_KEYS {
                let Some(value) = group.iter().find_map(|key| overrides.get(*key)) else {
                    continue;
                };
                for lang in &languages {
                    self.language_overrides
                        .entry(lang.clone())
                        .or_default()
                        .insert(canonical.to_string(), value.clone());
                }
            }
        }
    }

    /// Raw language-specific override bucket for `language_id` (case
    /// insensitive), if any.
    pub fn language_override_bucket(
        &self,
        language_id: &str,
    ) -> Option<&BTreeMap<String, Value>> {
        let language_id = language_id.trim();
        if language_id.is_empty() {
            return None;
        }
        self.language_overrides
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(language_id))
            .map(|(_, value)| value)
    }

    /// Effective settings for one language id: base values with every
    /// `"[lang]"` override applied on top.
    pub fn effective_for_language(&self, language_id: &str) -> Settings {
        let mut out = self.clone();
        out.language_overrides.clear();
        let Some(bucket) = self.language_override_bucket(language_id) else {
            return out;
        };
        let value = Value::Object(
            bucket
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        );
        let mut warnings = Vec::new();
        out.apply_value(&value, &mut warnings);
        out
    }

    /// Look up a raw language-specific value for `key` (accepting aliases).
    pub fn language_value(&self, language_id: &str, key: &str) -> Option<&Value> {
        let bucket = self.language_override_bucket(language_id)?;
        bucket.get(canonical_setting_key(key)?)
    }

    /// Resolve a boolean-like setting override for a language, returning
    /// `None` when the language does not override it. Accepts booleans and
    /// `on`/`off`-style strings (used by `editor.wordWrap`, line numbers).
    pub fn language_bool(&self, language_id: &str, key: &str) -> Option<bool> {
        let value = self.language_value(language_id, key)?;
        match value {
            Value::Bool(b) => Some(*b),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "on" | "true" | "yes" => Some(true),
                "off" | "false" | "no" => Some(false),
                _ => None,
            },
            Value::Number(n) => n.as_u64().map(|n| n > 0),
            _ => None,
        }
    }

    fn apply_value(&mut self, v: &Value, warnings: &mut Vec<String>) {
        if let Some(val) = Self::lookup(v, &["workbench.colorTheme", "theme"]) {
            match val.as_str() {
                Some(name) => {
                    let name = name.trim();
                    self.theme = crate::model::theme::builtin_theme_kind(name)
                        .unwrap_or_else(|| Theme::from_name(name));
                    self.color_theme = if name.is_empty() {
                        self.theme.name().to_string()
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
                        self.icon_theme = name.to_string();
                    }
                }
                None => warnings.push("workbench.iconTheme: expected a string".into()),
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.wordWrap", "wordWrap", "word_wrap"]) {
            self.word_wrap = match val {
                Value::Bool(b) => *b,
                Value::String(t) => {
                    let t = t.trim();
                    !(t.eq_ignore_ascii_case("off")
                        || t.eq_ignore_ascii_case("false")
                        || t.eq_ignore_ascii_case("no"))
                }
                _ => {
                    warnings.push("editor.wordWrap: expected \"on\"/\"off\" or bool".into());
                    self.word_wrap
                }
            };
        }
        if let Some(val) = Self::lookup(v, &["editor.minimap.enabled", "minimap"]) {
            if let Some(b) = val.as_bool() {
                self.minimap = b;
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.lineNumbers", "lineNumbers", "line_numbers"]) {
            self.line_numbers = match val {
                Value::Bool(b) => *b,
                Value::String(t) => !t.trim().eq_ignore_ascii_case("off"),
                _ => self.line_numbers,
            };
        }
        if let Some(val) = Self::lookup(v, &["breadcrumbs.enabled", "breadcrumbs"]) {
            if let Some(b) = val.as_bool() {
                self.breadcrumbs = b;
            }
        }
        if let Some(val) = Self::lookup(v, &["workbench.statusBar.visible"]) {
            if let Some(b) = val.as_bool() {
                self.status_bar_visible = b;
            }
        }
        // VS Code migrated from the legacy boolean to
        // `workbench.activityBar.location`, but still lets the old boolean win
        // when both are present.
        if let Some(val) =
            Self::lookup(v, &["workbench.activityBar.visible", "activityBar.visible"])
        {
            if let Some(b) = val.as_bool() {
                self.activity_bar_visible = b;
            }
        } else if let Some(val) = Self::lookup(v, &["workbench.activityBar.location"]) {
            if let Some(location) = val.as_str() {
                self.activity_bar_visible = !location.trim().eq_ignore_ascii_case("hidden");
            }
        }
        if let Some(val) = Self::lookup(v, &["window.menuBarVisibility"]) {
            if let Some(raw) = val.as_str() {
                let visibility = raw.trim().to_ascii_lowercase();
                self.menu_bar_visibility = match visibility.as_str() {
                    "default" | "classic" => "classic".to_string(),
                    "visible" | "toggle" | "hidden" | "compact" => visibility,
                    _ => self.menu_bar_visibility.clone(),
                };
            }
        }
        if let Some(val) = Self::lookup(v, &["files.autoSave", "autoSave", "auto_save"]) {
            if let Some(t) = val.as_str() {
                self.auto_save = t.to_string();
            }
        }
        if let Some(val) = Self::lookup(v, &["files.autoSaveDelay", "autoSaveDelay"]) {
            if let Some(n) = val.as_u64() {
                self.auto_save_delay_ms = n.clamp(100, MAX_AUTO_SAVE_DELAY_MS);
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.formatOnSave", "formatOnSave"]) {
            if let Some(b) = val.as_bool() {
                self.format_on_save = b;
            }
        }
        if let Some(val) = Self::lookup(
            v,
            &["files.trimTrailingWhitespace", "trimTrailingWhitespace"],
        ) {
            if let Some(b) = val.as_bool() {
                self.trim_trailing_whitespace = b;
            }
        }
        if let Some(val) = Self::lookup(
            v,
            &[
                "files.trimTrailingWhitespaceInRegexAndStrings",
                "trimTrailingWhitespaceInRegexAndStrings",
            ],
        ) {
            if let Some(b) = val.as_bool() {
                self.trim_trailing_whitespace_in_regex_and_strings = b;
            }
        }
        if let Some(val) = Self::lookup(
            v,
            &["files.trimFinalNewlines", "trimFinalNewlines"],
        ) {
            if let Some(b) = val.as_bool() {
                self.trim_final_newlines = b;
            }
        }
        if let Some(val) = Self::lookup(
            v,
            &["files.insertFinalNewline", "insertFinalNewline"],
        ) {
            if let Some(b) = val.as_bool() {
                self.insert_final_newline = b;
            }
        }
        if let Some(val) = Self::lookup(v, &["bucode.filesExclude", "files.exclude"]) {
            self.files_exclude = string_list(val);
        }
        if let Some(val) = Self::lookup(v, &["bucode.searchExclude", "search.exclude"]) {
            self.search_exclude = string_list(val);
        }
        if let Some(val) = Self::lookup(v, &["explorer.incrementalNaming"]) {
            match val.as_str().and_then(IncrementalNaming::parse) {
                Some(mode) => self.explorer_incremental_naming = mode,
                None => warnings.push(
                    "explorer.incrementalNaming: expected \"simple\", \"smart\", or \"disabled\""
                        .into(),
                ),
            }
        }
        if let Some(val) = Self::lookup(v, &["bucode.terminalShell", "terminal.integrated.shell"]) {
            if let Some(t) = val.as_str() {
                if !t.trim().is_empty() {
                    self.terminal_shell = Some(t.trim().to_string());
                }
            }
        }
        if let Some(val) = v.get(terminal_profiles_setting_key()) {
            self.terminal_profiles =
                parse_terminal_profiles(val, terminal_profiles_setting_key(), warnings);
        }
        if let Some(val) = v.get(terminal_default_profile_setting_key()) {
            match val.as_str() {
                Some(name) if !name.trim().is_empty() => {
                    self.terminal_default_profile = Some(name.trim().to_string());
                }
                Some(_) => self.terminal_default_profile = None,
                None if val.is_null() => self.terminal_default_profile = None,
                None => warnings.push(format!(
                    "{}: expected a string profile name",
                    terminal_default_profile_setting_key()
                )),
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
                        self.lsp_servers.insert(lang.clone(), parts);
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
                        self.debug_adapters.insert(debug_type.clone(), parts);
                    }
                }
            }
        }
    }

    /// Look up a configured terminal profile by name (exact, then
    /// case-insensitive).
    pub fn terminal_profile(&self, name: &str) -> Option<&TerminalProfile> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        self.terminal_profiles.get(name).or_else(|| {
            self.terminal_profiles
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, profile)| profile)
        })
    }

    /// The configured default terminal profile, if its name resolves.
    pub fn default_terminal_profile(&self) -> Option<&TerminalProfile> {
        self.terminal_default_profile
            .as_deref()
            .and_then(|name| self.terminal_profile(name))
    }

    /// Whether the titlebar menu bar is shown. VS Code hides it in compact,
    /// hidden, and toggle (until Alt is held) modes.
    pub fn menu_bar_visible(&self) -> bool {
        !matches!(
            self.menu_bar_visibility.as_str(),
            "hidden" | "compact" | "toggle"
        )
    }
}

/// Canonical settings keys and the accepted spellings for each, most
/// preferred first. Shared by alias normalization and the parity matrix
/// test that keeps `docs/parity.md` aligned with the parser.
pub const SETTING_KEYS: &[(&str, &[&str])] = &[
    ("workbench.colorTheme", &["workbench.colorTheme", "theme"]),
    ("workbench.iconTheme", &["workbench.iconTheme"]),
    (
        "editor.wordWrap",
        &["editor.wordWrap", "wordWrap", "word_wrap"],
    ),
    ("editor.minimap.enabled", &["editor.minimap.enabled", "minimap"]),
    (
        "editor.lineNumbers",
        &["editor.lineNumbers", "lineNumbers", "line_numbers"],
    ),
    ("breadcrumbs.enabled", &["breadcrumbs.enabled", "breadcrumbs"]),
    ("workbench.statusBar.visible", &["workbench.statusBar.visible"]),
    (
        "workbench.activityBar.visible",
        &["workbench.activityBar.visible", "activityBar.visible"],
    ),
    (
        "workbench.activityBar.location",
        &["workbench.activityBar.location"],
    ),
    ("window.menuBarVisibility", &["window.menuBarVisibility"]),
    ("files.autoSave", &["files.autoSave", "autoSave", "auto_save"]),
    (
        "files.autoSaveDelay",
        &["files.autoSaveDelay", "autoSaveDelay"],
    ),
    (
        "editor.formatOnSave",
        &["editor.formatOnSave", "formatOnSave"],
    ),
    (
        "files.trimTrailingWhitespace",
        &["files.trimTrailingWhitespace", "trimTrailingWhitespace"],
    ),
    (
        "files.trimTrailingWhitespaceInRegexAndStrings",
        &[
            "files.trimTrailingWhitespaceInRegexAndStrings",
            "trimTrailingWhitespaceInRegexAndStrings",
        ],
    ),
    (
        "files.trimFinalNewlines",
        &["files.trimFinalNewlines", "trimFinalNewlines"],
    ),
    (
        "files.insertFinalNewline",
        &["files.insertFinalNewline", "insertFinalNewline"],
    ),
    (
        "bucode.filesExclude",
        &["bucode.filesExclude", "files.exclude"],
    ),
    (
        "bucode.searchExclude",
        &["bucode.searchExclude", "search.exclude"],
    ),
    ("explorer.incrementalNaming", &["explorer.incrementalNaming"]),
    (
        "bucode.terminalShell",
        &["bucode.terminalShell", "terminal.integrated.shell"],
    ),
    (
        "terminal.integrated.profiles.linux",
        &["terminal.integrated.profiles.linux"],
    ),
    (
        "terminal.integrated.profiles.osx",
        &["terminal.integrated.profiles.osx"],
    ),
    (
        "terminal.integrated.profiles.windows",
        &["terminal.integrated.profiles.windows"],
    ),
    (
        "terminal.integrated.defaultProfile.linux",
        &["terminal.integrated.defaultProfile.linux"],
    ),
    (
        "terminal.integrated.defaultProfile.osx",
        &["terminal.integrated.defaultProfile.osx"],
    ),
    (
        "terminal.integrated.defaultProfile.windows",
        &["terminal.integrated.defaultProfile.windows"],
    ),
    ("bucode.lspServers", &["bucode.lspServers", "lspServers"]),
    (
        "bucode.debugAdapters",
        &["bucode.debugAdapters", "debugAdapters"],
    ),
];

/// Section/category metadata for the Settings editor and metadata-backed
/// search filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingCategory {
    Appearance,
    Editor,
    Files,
    Explorer,
    Terminal,
    Language,
    Debug,
    Workspace,
}

impl SettingCategory {
    pub fn label(self) -> &'static str {
        match self {
            SettingCategory::Appearance => "Appearance",
            SettingCategory::Editor => "Editor",
            SettingCategory::Files => "Files",
            SettingCategory::Explorer => "Explorer",
            SettingCategory::Terminal => "Terminal",
            SettingCategory::Language => "Language",
            SettingCategory::Debug => "Debug",
            SettingCategory::Workspace => "Workspace",
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            SettingCategory::Appearance => "appearance",
            SettingCategory::Editor => "editor",
            SettingCategory::Files => "files",
            SettingCategory::Explorer => "explorer",
            SettingCategory::Terminal => "terminal",
            SettingCategory::Language => "language",
            SettingCategory::Debug => "debug",
            SettingCategory::Workspace => "workspace",
        }
    }
}

/// UI-free schema metadata for a known core setting. The Settings editor
/// renders labels/descriptions and applies `@ext:`, `@tag:`, `@feature:` and
/// `@lang:` filters from this catalog so search and UI metadata cannot drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub category: SettingCategory,
    /// Extension that owns the setting (`vscode` for built-ins, `bucode` for
    /// bucode-specific keys).
    pub extension: &'static str,
    /// Feature area matched by `@feature:` and free-text search.
    pub feature: &'static str,
    /// Search tags matched by `@tag:` (case-insensitive substring).
    pub tags: &'static [&'static str],
    /// Whether the setting accepts `"[lang]"` override blocks.
    pub language_overridable: bool,
}

/// Static settings metadata catalog. Must cover every key in [`SETTING_KEYS`];
/// enforced by a unit test.
pub const SETTING_SPECS: &[SettingSpec] = &[
    SettingSpec {
        key: "workbench.colorTheme",
        label: "Color Theme",
        description: "Specifies the color theme used in the workbench.",
        category: SettingCategory::Appearance,
        extension: "vscode",
        feature: "themes",
        tags: &["theme", "color", "appearance"],
        language_overridable: false,
    },
    SettingSpec {
        key: "workbench.iconTheme",
        label: "File Icon Theme",
        description: "Specifies the file icon theme used in the workbench.",
        category: SettingCategory::Appearance,
        extension: "vscode",
        feature: "themes",
        tags: &["theme", "icon", "appearance"],
        language_overridable: false,
    },
    SettingSpec {
        key: "editor.wordWrap",
        label: "Word Wrap",
        description: "Controls how the editor wraps long lines.",
        category: SettingCategory::Editor,
        extension: "vscode",
        feature: "editor",
        tags: &["wrap", "editor", "lines"],
        language_overridable: true,
    },
    SettingSpec {
        key: "editor.minimap.enabled",
        label: "Minimap",
        description: "Controls whether the minimap is shown.",
        category: SettingCategory::Editor,
        extension: "vscode",
        feature: "editor",
        tags: &["minimap", "editor"],
        language_overridable: true,
    },
    SettingSpec {
        key: "editor.lineNumbers",
        label: "Line Numbers",
        description: "Controls whether line numbers are shown in the editor.",
        category: SettingCategory::Editor,
        extension: "vscode",
        feature: "editor",
        tags: &["line numbers", "editor"],
        language_overridable: true,
    },
    SettingSpec {
        key: "breadcrumbs.enabled",
        label: "Breadcrumbs",
        description: "Controls whether breadcrumbs are shown above the editor.",
        category: SettingCategory::Editor,
        extension: "vscode",
        feature: "editor",
        tags: &["breadcrumbs", "navigation"],
        language_overridable: true,
    },
    SettingSpec {
        key: "workbench.statusBar.visible",
        label: "Status Bar Visibility",
        description: "Controls whether the status bar is visible.",
        category: SettingCategory::Appearance,
        extension: "vscode",
        feature: "workbench",
        tags: &["status bar", "layout"],
        language_overridable: false,
    },
    SettingSpec {
        key: "workbench.activityBar.visible",
        label: "Activity Bar Visibility",
        description: "Controls whether the activity bar is visible.",
        category: SettingCategory::Appearance,
        extension: "vscode",
        feature: "workbench",
        tags: &["activity bar", "layout"],
        language_overridable: false,
    },
    SettingSpec {
        key: "workbench.activityBar.location",
        label: "Activity Bar Location",
        description: "Controls the location of the activity bar.",
        category: SettingCategory::Appearance,
        extension: "vscode",
        feature: "workbench",
        tags: &["activity bar", "layout"],
        language_overridable: false,
    },
    SettingSpec {
        key: "window.menuBarVisibility",
        label: "Menu Bar Visibility",
        description: "Controls the visibility of the menu bar.",
        category: SettingCategory::Appearance,
        extension: "vscode",
        feature: "workbench",
        tags: &["menu bar", "layout"],
        language_overridable: false,
    },
    SettingSpec {
        key: "files.autoSave",
        label: "Auto Save",
        description: "Controls auto save of editors that have unsaved changes.",
        category: SettingCategory::Files,
        extension: "vscode",
        feature: "files",
        tags: &["files", "autosave"],
        language_overridable: false,
    },
    SettingSpec {
        key: "files.autoSaveDelay",
        label: "Auto Save Delay",
        description: "Controls the delay in milliseconds after which an editor with unsaved changes is saved.",
        category: SettingCategory::Files,
        extension: "vscode",
        feature: "files",
        tags: &["files", "autosave"],
        language_overridable: false,
    },
    SettingSpec {
        key: "editor.formatOnSave",
        label: "Format On Save",
        description: "Formats a file on save using the active language server.",
        category: SettingCategory::Files,
        extension: "vscode",
        feature: "formatting",
        tags: &["format", "files", "editor"],
        language_overridable: true,
    },
    SettingSpec {
        key: "files.trimTrailingWhitespace",
        label: "Trim Trailing Whitespace",
        description: "Trims trailing whitespace when saving a file.",
        category: SettingCategory::Files,
        extension: "vscode",
        feature: "files",
        tags: &["whitespace", "save"],
        language_overridable: true,
    },
    SettingSpec {
        key: "files.trimTrailingWhitespaceInRegexAndStrings",
        label: "Trim Trailing Whitespace In Regex And Strings",
        description: "Removes trailing whitespace from multiline strings and regexes on save or when running Trim Trailing Whitespace.",
        category: SettingCategory::Files,
        extension: "vscode",
        feature: "files",
        tags: &["whitespace", "save"],
        language_overridable: true,
    },
    SettingSpec {
        key: "files.trimFinalNewlines",
        label: "Trim Final Newlines",
        description: "Trims all new lines after the final content in a file when saving.",
        category: SettingCategory::Files,
        extension: "vscode",
        feature: "files",
        tags: &["newline", "save"],
        language_overridable: true,
    },
    SettingSpec {
        key: "files.insertFinalNewline",
        label: "Insert Final Newline",
        description: "Ensures a file ends in a newline when saving.",
        category: SettingCategory::Files,
        extension: "vscode",
        feature: "files",
        tags: &["newline", "save"],
        language_overridable: true,
    },
    SettingSpec {
        key: "bucode.filesExclude",
        label: "Files: Exclude",
        description: "Configure glob patterns for excluding files and folders.",
        category: SettingCategory::Files,
        extension: "bucode",
        feature: "search",
        tags: &["files", "exclude", "explorer", "search"],
        language_overridable: false,
    },
    SettingSpec {
        key: "bucode.searchExclude",
        label: "Search: Exclude",
        description: "Configure glob patterns for excluding files and folders in search.",
        category: SettingCategory::Files,
        extension: "bucode",
        feature: "search",
        tags: &["search", "exclude", "files"],
        language_overridable: false,
    },
    SettingSpec {
        key: "explorer.incrementalNaming",
        label: "Explorer: Incremental Naming",
        description: "Controls how incremental names are generated when copying or moving files in the Explorer.",
        category: SettingCategory::Explorer,
        extension: "vscode",
        feature: "explorer",
        tags: &["explorer", "files", "copy"],
        language_overridable: false,
    },
    SettingSpec {
        key: "bucode.terminalShell",
        label: "Terminal Shell",
        description: "The shell used by the integrated terminal.",
        category: SettingCategory::Terminal,
        extension: "bucode",
        feature: "terminal",
        tags: &["terminal", "shell"],
        language_overridable: false,
    },
    SettingSpec {
        key: "terminal.integrated.profiles.linux",
        label: "Terminal Profiles (Linux)",
        description: "Defines the terminal profiles for Linux.",
        category: SettingCategory::Terminal,
        extension: "vscode",
        feature: "terminal",
        tags: &["terminal", "profile", "shell"],
        language_overridable: false,
    },
    SettingSpec {
        key: "terminal.integrated.profiles.osx",
        label: "Terminal Profiles (macOS)",
        description: "Defines the terminal profiles for macOS.",
        category: SettingCategory::Terminal,
        extension: "vscode",
        feature: "terminal",
        tags: &["terminal", "profile", "shell"],
        language_overridable: false,
    },
    SettingSpec {
        key: "terminal.integrated.profiles.windows",
        label: "Terminal Profiles (Windows)",
        description: "Defines the terminal profiles for Windows.",
        category: SettingCategory::Terminal,
        extension: "vscode",
        feature: "terminal",
        tags: &["terminal", "profile", "shell"],
        language_overridable: false,
    },
    SettingSpec {
        key: "terminal.integrated.defaultProfile.linux",
        label: "Default Terminal Profile (Linux)",
        description: "The default terminal profile on Linux.",
        category: SettingCategory::Terminal,
        extension: "vscode",
        feature: "terminal",
        tags: &["terminal", "profile", "shell"],
        language_overridable: false,
    },
    SettingSpec {
        key: "terminal.integrated.defaultProfile.osx",
        label: "Default Terminal Profile (macOS)",
        description: "The default terminal profile on macOS.",
        category: SettingCategory::Terminal,
        extension: "vscode",
        feature: "terminal",
        tags: &["terminal", "profile", "shell"],
        language_overridable: false,
    },
    SettingSpec {
        key: "terminal.integrated.defaultProfile.windows",
        label: "Default Terminal Profile (Windows)",
        description: "The default terminal profile on Windows.",
        category: SettingCategory::Terminal,
        extension: "vscode",
        feature: "terminal",
        tags: &["terminal", "profile", "shell"],
        language_overridable: false,
    },
    SettingSpec {
        key: "bucode.lspServers",
        label: "Language Servers",
        description: "Configure the language servers started by bucode.",
        category: SettingCategory::Language,
        extension: "bucode",
        feature: "lsp",
        tags: &["language", "lsp", "servers"],
        language_overridable: false,
    },
    SettingSpec {
        key: "bucode.debugAdapters",
        label: "Debug Adapters",
        description: "Configure debug adapters started by bucode.",
        category: SettingCategory::Debug,
        extension: "bucode",
        feature: "debug",
        tags: &["debug", "debugger", "adapters"],
        language_overridable: false,
    },
];

/// Metadata for a known setting, accepting any alias spelling.
pub fn setting_spec(key: &str) -> Option<&'static SettingSpec> {
    let canonical = canonical_setting_key(key)?;
    SETTING_SPECS.iter().find(|spec| spec.key == canonical)
}

/// All catalog specs in a section, in catalog order.
pub fn setting_specs_in_category(
    category: SettingCategory,
) -> impl Iterator<Item = &'static SettingSpec> {
    SETTING_SPECS
        .iter()
        .filter(move |spec| spec.category == category)
}

/// Canonicalize alias settings keys within a single settings layer. When a
/// layer defines more than one spelling of the same setting, the first listed
/// alias wins, matching [`Settings::lookup`].
fn normalize_alias_keys(value: &mut Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    // Language override blocks are nested objects with the same setting
    // aliases; normalize them per layer before higher layers merge in.
    for (selector, child) in obj.iter_mut() {
        if parse_language_selector(selector).is_some() {
            normalize_alias_keys(child);
        }
    }
    for &(canonical, group) in SETTING_KEYS {
        if group.len() <= 1 {
            continue;
        }
        let chosen = group.iter().find_map(|key| obj.get(*key).cloned());
        if let Some(chosen) = chosen {
            for key in group {
                obj.remove(*key);
            }
            obj.insert(canonical.to_string(), chosen);
        }
    }
}

/// Parse a `terminal.integrated.profiles.*` object into typed profiles.
fn parse_terminal_profiles(
    v: &Value,
    key: &str,
    warnings: &mut Vec<String>,
) -> BTreeMap<String, TerminalProfile> {
    let mut out = BTreeMap::new();
    let Some(obj) = v.as_object() else {
        warnings.push(format!("{key}: expected an object"));
        return out;
    };
    for (name, raw) in obj {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if raw.is_null() {
            // VS Code uses null to remove a built-in profile.
            out.remove(name);
            continue;
        }
        let Some(entry) = raw.as_object() else {
            warnings.push(format!("{key}.{name}: expected an object"));
            continue;
        };
        let path = entry
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(str::to_string);
        let args = match entry.get("args") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect(),
            Some(Value::String(raw)) => crate::services::pty::split_command_line(raw),
            Some(Value::Null) | None => Vec::new(),
            Some(_) => {
                warnings.push(format!("{key}.{name}.args: expected string or string[]"));
                Vec::new()
            }
        };
        let env = match entry.get("env") {
            Some(Value::Object(map)) => map
                .iter()
                .filter_map(|(env_key, value)| {
                    value.as_str().map(|text| (env_key.clone(), text.to_string()))
                })
                .collect(),
            Some(Value::Null) | None => BTreeMap::new(),
            Some(_) => {
                warnings.push(format!("{key}.{name}.env: expected an object"));
                BTreeMap::new()
            }
        };
        let cwd = entry
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(str::to_string);
        out.insert(
            name.to_string(),
            TerminalProfile {
                name: name.to_string(),
                path,
                args,
                env,
                cwd,
            },
        );
    }
    out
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

/// Parse a VS Code language-override selector such as `[rust]` or
/// `[javascript][typescript]` into lowercase language ids.
fn parse_language_selector(selector: &str) -> Option<Vec<String>> {
    let mut rest = selector.trim();
    if !rest.starts_with('[') {
        return None;
    }
    let mut languages = Vec::new();
    while !rest.is_empty() {
        if !rest.starts_with('[') {
            return None;
        }
        let close = rest[1..].find(']')? + 1;
        let lang = rest[1..close].trim().to_ascii_lowercase();
        if lang.is_empty() {
            return None;
        }
        languages.push(lang);
        rest = &rest[close + 1..];
    }
    if languages.is_empty() {
        None
    } else {
        Some(languages)
    }
}

/// Canonical key for any known alias spelling, if the key is recognized.
fn canonical_setting_key(key: &str) -> Option<&'static str> {
    for &(canonical, group) in SETTING_KEYS {
        if group.contains(&key) {
            return Some(canonical);
        }
    }
    None
}

/// All accepted spellings for `key`, canonical first. Unknown keys map to a
/// single-element slice containing only `key`.
pub fn setting_key_group(key: &str) -> Vec<&str> {
    for &(_, group) in SETTING_KEYS {
        if group.contains(&key) {
            return group.to_vec();
        }
    }
    vec![key]
}

/// Look up a setting in a raw settings object, accepting any known alias
/// spelling as either a flat or dotted nested key.
pub fn value_setting<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    let obj = value.as_object()?;
    for candidate in setting_key_group(key) {
        if let Some(found) = obj.get(candidate) {
            return Some(found);
        }
        if candidate.contains('.') {
            let mut cursor: &Value = value;
            let mut found = true;
            for part in candidate.split('.') {
                match cursor.as_object().and_then(|o| o.get(part)) {
                    Some(next) => cursor = next,
                    None => {
                        found = false;
                        break;
                    }
                }
            }
            if found {
                return Some(cursor);
            }
        }
    }
    None
}

/// Whether a raw settings object explicitly defines `key` (or an alias).
pub fn value_has_setting(value: &Value, key: &str) -> bool {
    value_setting(value, key).is_some()
}

/// Look up a language-override setting (`"[lang]": { key: value }`) inside a
/// raw settings object, matching combined selectors case-insensitively.
pub fn value_language_setting<'a>(
    value: &'a Value,
    language_id: &str,
    key: &str,
) -> Option<&'a Value> {
    let obj = value.as_object()?;
    let lang = language_id.trim().to_ascii_lowercase();
    if lang.is_empty() {
        return None;
    }
    let mut found = None;
    for (selector, child) in obj {
        let Some(languages) = parse_language_selector(selector) else {
            continue;
        };
        if languages.iter().any(|l| l == &lang) {
            if let Some(v) = value_setting(child, key) {
                found = Some(v);
            }
        }
    }
    found
}

/// Parse one settings file for UI inspection. Missing, malformed, or
/// non-object files yield an empty object rather than an error so the
/// Settings page can still render.
pub fn settings_file_values(path: &Path) -> Value {
    match read_settings_text(path) {
        Ok(text) => match parse_jsonc(&text) {
            Ok(value) if value.is_object() => value,
            _ => Value::Object(Map::new()),
        },
        Err(_) => Value::Object(Map::new()),
    }
}

/// Whether a settings file explicitly defines `key` or one of its aliases.
pub fn settings_file_has_key(path: &Path, key: &str) -> bool {
    value_has_setting(&settings_file_values(path), key)
}

/// Merge one setting into a settings.json file (creating it only when missing
/// or empty), keeping all other keys. Malformed or non-object existing JSON is
/// an error and is left untouched rather than overwritten.
pub fn write_setting_file(path: &Path, key: &str, value: Value) -> Result<(), String> {
    let mut root = load_editable_settings(path)?;
    if let Some(obj) = root.as_object_mut() {
        // Drop stale alias spellings so the file does not keep two conflicting
        // values (the first alias in SETTING_KEYS would otherwise win on load).
        for alias in setting_key_group(key) {
            if alias != key {
                obj.remove(alias);
                if alias.contains('.') {
                    let parts: Vec<&str> = alias.split('.').collect();
                    remove_nested_key(obj, &parts);
                }
            }
        }
        obj.insert(key.to_string(), value);
    }
    save_editable_settings(path, &root)
}

fn load_editable_settings(path: &Path) -> Result<Value, String> {
    ensure_regular_or_missing(path)?;
    match read_settings_text(path) {
        Ok(text) => {
            let parsed = parse_jsonc(&text)
                .map_err(|e| format!("{}: malformed settings JSON: {e}", path.display()))?;
            if !parsed.is_object() {
                return Err(format!(
                    "{}: settings root must be a JSON object",
                    path.display()
                ));
            }
            Ok(parsed)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Map::new())),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn save_editable_settings(path: &Path, root: &Value) -> Result<(), String> {
    let pretty = serde_json::to_string_pretty(root).map_err(|e| e.to_string())?;
    // Reuse the existing atomic writer (temp file + rename) so a crash or
    // concurrent reader never observes a truncated settings file.
    crate::services::persist::write_atomic(path, &format!("{pretty}\n"))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn normalize_language_id(language_id: &str) -> String {
    language_id.trim().to_ascii_lowercase()
}

/// Find a selector block in `obj` covering `language_id`; prefer a
/// single-language block over a combined selector.
fn find_language_selector(
    obj: &Map<String, Value>,
    language_id: &str,
) -> Option<String> {
    let lang = normalize_language_id(language_id);
    let mut combined: Option<&String> = None;
    for selector in obj.keys() {
        let Some(languages) = parse_language_selector(selector) else {
            continue;
        };
        if !languages.iter().any(|l| l == &lang) {
            continue;
        }
        if languages.len() == 1 {
            return Some(selector.clone());
        }
        if combined.is_none() {
            combined = Some(selector);
        }
    }
    combined.cloned()
}

fn remove_setting_aliases(obj: &mut Map<String, Value>, key: &str, keep: Option<&str>) {
    for alias in setting_key_group(key) {
        if Some(alias) == keep {
            continue;
        }
        obj.remove(alias);
        if alias.contains('.') {
            let parts: Vec<&str> = alias.split('.').collect();
            remove_nested_key(obj, &parts);
        }
    }
}

/// Write a language-specific override (`"[lang]": { key: value }`) into a
/// settings file, creating or reusing the matching selector block.
pub fn write_setting_file_language(
    path: &Path,
    language_id: &str,
    key: &str,
    value: Value,
) -> Result<(), String> {
    let lang = normalize_language_id(language_id);
    if lang.is_empty() {
        return Err("language id cannot be empty".to_string());
    }
    let mut root = load_editable_settings(path)?;
    if let Some(obj) = root.as_object_mut() {
        let selector = match find_language_selector(obj, &lang) {
            Some(selector) => selector,
            None => format!("[{lang}]"),
        };
        let block = obj
            .entry(selector)
            .or_insert_with(|| Value::Object(Map::new()));
        if !block.is_object() {
            *block = Value::Object(Map::new());
        }
        if let Some(overrides) = block.as_object_mut() {
            remove_setting_aliases(overrides, key, Some(key));
            overrides.insert(key.to_string(), value);
        }
    }
    save_editable_settings(path, &root)
}

/// Remove a language-specific override from every matching selector block,
/// dropping selector blocks that become empty. Missing keys are a no-op.
pub fn delete_setting_file_language(
    path: &Path,
    language_id: &str,
    key: &str,
) -> Result<(), String> {
    let lang = normalize_language_id(language_id);
    if lang.is_empty() {
        return Ok(());
    }
    ensure_regular_or_missing(path)?;
    let text = match read_settings_text(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut root = parse_jsonc(&text)
        .map_err(|e| format!("{}: malformed settings JSON: {e}", path.display()))?;
    if !root.is_object() {
        return Err(format!(
            "{}: settings root must be a JSON object",
            path.display()
        ));
    }
    let mut removed_any = false;
    let mut empty_selectors: Vec<String> = Vec::new();
    if let Some(obj) = root.as_object_mut() {
        for (selector, block) in obj.iter_mut() {
            let Some(languages) = parse_language_selector(selector) else {
                continue;
            };
            if !languages.iter().any(|l| l == &lang) {
                continue;
            }
            let Some(overrides) = block.as_object_mut() else {
                continue;
            };
            for candidate in setting_key_group(key) {
                removed_any |= overrides.remove(candidate).is_some();
                if candidate.contains('.') {
                    let parts: Vec<&str> = candidate.split('.').collect();
                    removed_any |= remove_nested_key(overrides, &parts);
                }
            }
            if overrides.is_empty() {
                empty_selectors.push(selector.clone());
            }
        }
        for selector in empty_selectors {
            obj.remove(&selector);
        }
    }
    if !removed_any {
        return Ok(());
    }
    save_editable_settings(path, &root)
}

/// Merge one setting into the user's `settings.json`.
pub fn write_user_setting(config: &Path, key: &str, value: Value) -> Result<(), String> {
    write_setting_file(&user_settings_path(config), key, value)
}

/// Merge one setting into the workspace's `.bucode/settings.json`.
pub fn write_workspace_setting(root: &Path, key: &str, value: Value) -> Result<(), String> {
    ensure_workspace_settings_dir(root)?;
    write_setting_file(&workspace_settings_path(root), key, value)
}

/// Merge a language-specific setting into the user's `settings.json`.
pub fn write_user_setting_language(
    config: &Path,
    language_id: &str,
    key: &str,
    value: Value,
) -> Result<(), String> {
    write_setting_file_language(&user_settings_path(config), language_id, key, value)
}

/// Merge a language-specific setting into the workspace's `.bucode/settings.json`.
pub fn write_workspace_setting_language(
    root: &Path,
    language_id: &str,
    key: &str,
    value: Value,
) -> Result<(), String> {
    ensure_workspace_settings_dir(root)?;
    write_setting_file_language(&workspace_settings_path(root), language_id, key, value)
}

/// Remove one setting from a settings.json file. Missing files/keys are a
/// no-op; malformed or non-object existing JSON is an error and is left
/// untouched rather than overwritten.
pub fn delete_setting_file(path: &Path, key: &str) -> Result<(), String> {
    ensure_regular_or_missing(path)?;
    let text = match read_settings_text(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut root = parse_jsonc(&text)
        .map_err(|e| format!("{}: malformed settings JSON: {e}", path.display()))?;
    if !root.is_object() {
        return Err(format!(
            "{}: settings root must be a JSON object",
            path.display()
        ));
    }
    let removed = match root.as_object_mut() {
        Some(obj) => {
            let mut removed_any = false;
            for candidate in setting_key_group(key) {
                removed_any |= obj.remove(candidate).is_some();
                if candidate.contains('.') {
                    let parts: Vec<&str> = candidate.split('.').collect();
                    removed_any |= remove_nested_key(obj, &parts);
                }
            }
            removed_any
        }
        None => false,
    };
    // Do not rewrite (and reformat) a file when there was nothing to delete.
    if !removed {
        return Ok(());
    }
    let pretty = serde_json::to_string_pretty(&root).map_err(|e| e.to_string())?;
    crate::services::persist::write_atomic(path, &format!("{pretty}\n"))
        .map_err(|e| format!("{}: {e}", path.display()))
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
    if removed && child.is_empty() {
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
    ensure_workspace_settings_dir(root)?;
    delete_setting_file(&workspace_settings_path(root), key)
}

/// Remove a language-specific setting from the user's `settings.json`.
pub fn delete_user_setting_language(
    config: &Path,
    language_id: &str,
    key: &str,
) -> Result<(), String> {
    delete_setting_file_language(&user_settings_path(config), language_id, key)
}

/// Remove a language-specific setting from the workspace's `.bucode/settings.json`.
pub fn delete_workspace_setting_language(
    root: &Path,
    language_id: &str,
    key: &str,
) -> Result<(), String> {
    ensure_workspace_settings_dir(root)?;
    delete_setting_file_language(&workspace_settings_path(root), language_id, key)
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
    fn setting_catalog_matches_known_keys_and_aliases() {
        assert_eq!(SETTING_SPECS.len(), SETTING_KEYS.len());
        let mut seen = std::collections::BTreeSet::new();
        for spec in SETTING_SPECS {
            assert!(seen.insert(spec.key), "duplicate setting spec {}", spec.key);
            assert!(
                SETTING_KEYS.iter().any(|(key, _)| *key == spec.key),
                "catalog key {} missing from SETTING_KEYS",
                spec.key
            );
            assert!(!spec.label.trim().is_empty(), "empty label for {}", spec.key);
            assert!(
                !spec.description.trim().is_empty(),
                "empty description for {}",
                spec.key
            );
            assert!(!spec.extension.trim().is_empty());
            assert!(!spec.feature.trim().is_empty());
            assert!(!spec.tags.is_empty());
            assert_eq!(
                setting_spec(spec.key).map(|found| found.key),
                Some(spec.key)
            );
        }
        for &(canonical, group) in SETTING_KEYS {
            assert!(
                SETTING_SPECS.iter().any(|spec| spec.key == canonical),
                "SETTING_KEYS entry {canonical} missing from catalog"
            );
            for alias in group {
                assert_eq!(
                    setting_spec(alias).map(|spec| spec.key),
                    Some(canonical),
                    "alias {alias} should resolve to {canonical}"
                );
            }
        }
        assert_eq!(setting_spec("unknown.setting"), None);
        assert_eq!(
            setting_specs_in_category(SettingCategory::Terminal).count(),
            7
        );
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
                "files.trimTrailingWhitespace": true,
                "files.trimTrailingWhitespaceInRegexAndStrings": false,
                "files.trimFinalNewlines": true,
                "files.insertFinalNewline": true,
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
        assert!(s.trim_trailing_whitespace);
        assert!(!s.trim_trailing_whitespace_in_regex_and_strings);
        assert!(s.trim_final_newlines);
        assert!(s.insert_final_newline);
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
    fn loads_terminal_profiles_and_default_profile() {
        let cfg = temp_dir("term-profiles");
        std::fs::create_dir_all(cfg.join("User")).unwrap();
        let profiles_key = terminal_profiles_setting_key();
        let default_key = terminal_default_profile_setting_key();
        let text = format!(
            r#"{{
                "{profiles_key}": {{
                    "bash": {{ "path": "/bin/bash", "args": ["-l", "-i"], "env": {{ "TERM_PROFILE": "bash" }}, "cwd": "${{workspaceFolder}}/sub" }},
                    "plain": {{ "args": "-l --noprofile" }},
                    "removed": null
                }},
                "{default_key}": "bash"
            }}"#
        );
        std::fs::write(cfg.join("User/settings.json"), text).unwrap();
        let (s, warnings) = Settings::load(&cfg, None);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(s.terminal_default_profile.as_deref(), Some("bash"));
        assert_eq!(s.default_terminal_profile().map(|p| p.name.as_str()), Some("bash"));
        let bash = s.terminal_profile("BASH").expect("case-insensitive lookup");
        assert_eq!(bash.path.as_deref(), Some("/bin/bash"));
        assert_eq!(bash.args, vec!["-l".to_string(), "-i".to_string()]);
        assert_eq!(bash.env["TERM_PROFILE"], "bash");
        assert_eq!(bash.cwd.as_deref(), Some("${workspaceFolder}/sub"));
        let plain = s.terminal_profile("plain").unwrap();
        assert!(plain.path.is_none());
        assert_eq!(plain.args, vec!["-l".to_string(), "--noprofile".to_string()]);
        assert!(s.terminal_profile("removed").is_none());
        let _ = std::fs::remove_dir_all(&cfg);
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

    #[test]
    fn write_and_delete_refuse_to_clobber_malformed_or_non_object_json() {
        let dir = temp_dir("no-clobber");
        let path = dir.join("settings.json");
        let malformed = "{ \"a\": \"unterminated";
        std::fs::write(&path, malformed).unwrap();
        assert!(write_setting_file(&path, "theme", Value::String("Light Modern".into())).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);
        assert!(delete_setting_file(&path, "theme").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), malformed);

        let non_object = "[1, 2, 3]";
        std::fs::write(&path, non_object).unwrap();
        assert!(write_setting_file(&path, "theme", Value::String("Light Modern".into())).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), non_object);
        assert!(delete_setting_file(&path, "theme").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), non_object);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_setting_creates_missing_or_empty_file_and_keeps_commas_in_strings() {
        let dir = temp_dir("write-new");
        let path = dir.join("settings.json");
        write_setting_file(&path, "editor.wordWrap", Value::String("on".into())).unwrap();
        let root = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["editor.wordWrap"], "on");
        std::fs::write(&path, "").unwrap();
        write_setting_file(&path, "theme", Value::String("Dark".into())).unwrap();
        let root = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["theme"], "Dark");
        // A trailing-comma pass must not corrupt string contents like ",}".
        let v = parse_jsonc(r#"{ "a": "x,}", "b": "y,]", "c": [1,], }"#).unwrap();
        assert_eq!(v["a"], "x,}");
        assert_eq!(v["b"], "y,]");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn higher_layer_alias_key_wins_regardless_of_spelling() {
        let cfg = temp_dir("alias-cfg");
        let root = temp_dir("alias-ws");
        std::fs::create_dir_all(cfg.join("User")).unwrap();
        std::fs::create_dir_all(root.join(".vscode")).unwrap();
        std::fs::write(
            cfg.join("User/settings.json"),
            r#"{ "theme": "Light Modern" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join(".vscode/settings.json"),
            r#"{ "workbench.colorTheme": "Monokai" }"#,
        )
        .unwrap();
        let (s, warnings) = Settings::load(&cfg, Some(&root));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(s.theme, Theme::Dark);
        assert_eq!(s.color_theme, "Monokai");
        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn normalizes_boolean_strings_and_clamps_auto_save_delay() {
        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.wordWrap": " OFF ",
                "editor.lineNumbers": " Off ",
                "files.autoSaveDelay": u64::MAX,
            }),
            &mut warnings,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!s.word_wrap);
        assert!(!s.line_numbers);
        assert_eq!(s.auto_save_delay_ms, MAX_AUTO_SAVE_DELAY_MS);

        let s = Settings::from_value(
            &serde_json::json!({
                "editor.wordWrap": "On",
                "editor.lineNumbers": "ON",
                "files.autoSaveDelay": 1,
            }),
            &mut warnings,
        );
        assert!(s.word_wrap);
        assert!(s.line_numbers);
        assert_eq!(s.auto_save_delay_ms, 100);
    }

    #[test]
    fn menu_bar_visibility_reads_window_setting() {
        let mut warnings = Vec::new();
        for (raw, expected) in [
            ("default", true),
            ("classic", true),
            ("visible", true),
            ("compact", false),
            ("hidden", false),
            ("toggle", false),
        ] {
            let s = Settings::from_value(
                &serde_json::json!({ "window.menuBarVisibility": raw }),
                &mut warnings,
            );
            assert_eq!(s.menu_bar_visible(), expected, "visibility {raw}");
            assert_eq!(s.menu_bar_visibility, if raw == "default" { "classic" } else { raw });
        }
        assert!(warnings.is_empty(), "{warnings:?}");
        let s = Settings::from_value(&serde_json::json!({}), &mut warnings);
        assert!(s.menu_bar_visible());
        assert_eq!(s.menu_bar_visibility, "classic");
    }

    #[test]
    fn activity_bar_visibility_reads_legacy_boolean_and_location() {
        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({ "workbench.activityBar.location": "hidden" }),
            &mut warnings,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!s.activity_bar_visible);

        let s = Settings::from_value(
            &serde_json::json!({ "workbench.activityBar.location": "top" }),
            &mut warnings,
        );
        assert!(s.activity_bar_visible);

        // The legacy boolean overrides location when both are set, matching
        // VS Code's migration behavior.
        let s = Settings::from_value(
            &serde_json::json!({
                "workbench.activityBar.location": "hidden",
                "workbench.activityBar.visible": true
            }),
            &mut warnings,
        );
        assert!(s.activity_bar_visible);
        let s = Settings::from_value(
            &serde_json::json!({
                "workbench.activityBar.location": "top",
                "workbench.activityBar.visible": false
            }),
            &mut warnings,
        );
        assert!(!s.activity_bar_visible);
    }

    #[test]
    fn language_specific_overrides_merge_across_layers_and_apply_by_language() {
        let cfg = temp_dir("lang-cfg");
        let root = temp_dir("lang-ws");
        std::fs::create_dir_all(cfg.join("User")).unwrap();
        std::fs::create_dir_all(root.join(".vscode")).unwrap();
        std::fs::write(
            cfg.join("User/settings.json"),
            r#"{
                "editor.wordWrap": "off",
                "[rust]": {
                    "editor.wordWrap": "on",
                    "editor.minimap.enabled": false,
                    "wordWrap": "on"
                },
                "[javascript][typescript]": {
                    "editor.lineNumbers": "off",
                    "editor.formatOnSave": true
                }
            }"#,
        )
        .unwrap();
        std::fs::write(
            root.join(".vscode/settings.json"),
            r#"{
                "[rust]": {
                    "editor.wordWrap": "off",
                    "files.insertFinalNewline": true
                }
            }"#,
        )
        .unwrap();
        let (s, warnings) = Settings::load(&cfg, Some(&root));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!s.word_wrap);
        assert_eq!(s.language_bool("rust", "editor.wordWrap"), Some(false));
        assert_eq!(s.language_bool("rust", "editor.minimap.enabled"), Some(false));
        assert_eq!(s.language_bool("javascript", "editor.lineNumbers"), Some(false));
        assert_eq!(s.language_bool("typescript", "editor.lineNumbers"), Some(false));
        assert!(s.language_bool("python", "editor.lineNumbers").is_none());

        let rust = s.effective_for_language("rust");
        assert!(!rust.word_wrap, "workspace language override must win");
        assert!(!rust.minimap);
        assert!(rust.insert_final_newline);
        assert!(rust.language_overrides.is_empty());

        let js = s.effective_for_language("JavaScript");
        assert!(!js.line_numbers);
        assert!(js.format_on_save);
        assert!(!js.word_wrap);

        // Combined selectors expand into each language id.
        let mut ids: Vec<&str> = s.language_overrides.keys().map(String::as_str).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec!["javascript", "rust", "typescript"]);
        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn language_override_values_write_and_delete_in_settings_file() {
        let dir = temp_dir("lang-write");
        std::fs::create_dir_all(dir.join("User")).unwrap();
        let path = user_settings_path(&dir);
        write_setting_file_language(&path, "Rust", "editor.wordWrap", Value::String("off".into()))
            .unwrap();
        write_setting_file_language(
            &path,
            "rust",
            "editor.minimap.enabled",
            Value::Bool(false),
        )
        .unwrap();
        // Combined selectors are matched and reused for a language they cover.
        write_setting_file(
            &path,
            "[javascript][typescript]",
            serde_json::json!({ "editor.lineNumbers": "off" }),
        )
        .unwrap();
        write_setting_file_language(
            &path,
            "typescript",
            "editor.formatOnSave",
            Value::Bool(true),
        )
        .unwrap();
        let root = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["[rust]"]["editor.wordWrap"], "off");
        assert_eq!(root["[rust]"]["editor.minimap.enabled"], false);
        assert_eq!(
            root["[javascript][typescript]"]["editor.lineNumbers"],
            "off"
        );
        assert_eq!(
            root["[javascript][typescript]"]["editor.formatOnSave"],
            true
        );
        assert_eq!(
            value_language_setting(&root, "rust", "editor.wordWrap"),
            Some(&Value::String("off".into()))
        );
        assert_eq!(
            value_language_setting(&root, "javascript", "editor.lineNumbers"),
            Some(&Value::String("off".into()))
        );
        let (s, warnings) = Settings::load(&dir, None);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(s.language_bool("rust", "editor.wordWrap"), Some(false));
        assert_eq!(
            s.language_bool("typescript", "editor.formatOnSave"),
            Some(true)
        );

        // Deleting removes alias spellings, drops empty blocks, and is a no-op
        // when the override is absent.
        write_setting_file_language(&path, "rust", "editor.wordWrap", Value::String("on".into()))
            .unwrap();
        delete_setting_file_language(&path, "rust", "editor.wordWrap").unwrap();
        assert_eq!(
            value_language_setting(
                &parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap(),
                "rust",
                "editor.wordWrap"
            ),
            None
        );
        let root = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(root["[rust]"]["editor.minimap.enabled"], false);
        delete_setting_file_language(&path, "rust", "editor.minimap.enabled").unwrap();
        let root = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root.get("[rust]").is_none());
        let before = std::fs::read_to_string(&path).unwrap();
        delete_setting_file_language(&path, "rust", "editor.wordWrap").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

        // Alias spellings are dropped when writing the canonical key.
        write_setting_file(&path, "[python]", serde_json::json!({ "wordWrap": "on" })).unwrap();
        write_setting_file_language(&path, "python", "editor.wordWrap", Value::String("off".into()))
            .unwrap();
        let root = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root["[python]"].get("wordWrap").is_none());
        assert_eq!(root["[python]"]["editor.wordWrap"], "off");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scope_presence_and_reset_understand_aliases_and_nested_keys() {
        let dir = temp_dir("scope-presence");
        let path = dir.join("settings.json");
        std::fs::write(
            &path,
            r#"{
                "theme": "Light Modern",
                "wordWrap": "on",
                "sample": { "nested": 1, "keep": 2 }
            }"#,
        )
        .unwrap();
        assert!(settings_file_has_key(&path, "workbench.colorTheme"));
        assert!(value_has_setting(
            &settings_file_values(&path),
            "editor.wordWrap"
        ));
        assert!(settings_file_has_key(&path, "sample.nested"));
        assert!(!settings_file_has_key(&path, "editor.minimap.enabled"));

        // Resetting a canonical key removes every alias spelling.
        std::fs::write(
            &path,
            r#"{ "workbench.colorTheme": "Dark", "theme": "Light" }"#,
        )
        .unwrap();
        delete_setting_file(&path, "workbench.colorTheme").unwrap();
        let root = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root.get("workbench.colorTheme").is_none());
        assert!(root.get("theme").is_none());

        // Writing one spelling drops stale alias spellings from the same group.
        std::fs::write(&path, r#"{ "theme": "Light Modern", "keep": true }"#).unwrap();
        write_setting_file(
            &path,
            "workbench.colorTheme",
            Value::String("Monokai".into()),
        )
        .unwrap();
        let root = parse_jsonc(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(root.get("theme").is_none());
        assert_eq!(root["workbench.colorTheme"], "Monokai");
        assert_eq!(root["keep"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_missing_key_leaves_file_bytes_untouched() {
        let dir = temp_dir("delete-missing");
        let path = dir.join("settings.json");
        let original = "{\n  // keep formatting\n  \"a\": 1,\n  \"empty\": {}\n}\n";
        std::fs::write(&path, original).unwrap();
        delete_setting_file(&path, "missing").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        delete_setting_file(&path, "a.nested").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        delete_setting_file(&path, "empty.missing").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn writes_and_deletes_refuse_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink");
        let target = dir.join("target.json");
        std::fs::write(&target, "{\"keep\":1}").unwrap();
        let link = dir.join("settings.json");
        symlink(&target, &link).unwrap();
        let write_err =
            write_setting_file(&link, "theme", Value::String("Dark".into())).unwrap_err();
        assert!(write_err.contains("symlink"), "{write_err}");
        let delete_err = delete_setting_file(&link, "keep").unwrap_err();
        assert!(delete_err.contains("symlink"), "{delete_err}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{\"keep\":1}");

        let ws = dir.join("ws");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, ws.join(".bucode")).unwrap();
        let err = write_workspace_setting(&ws, "theme", Value::String("Dark".into())).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert!(delete_workspace_setting(&ws, "theme").is_err());
        assert!(!outside.join("settings.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_local_extension_trust_requires_user_setting() {
        let cfg = temp_dir("trust-cfg");
        let root = temp_dir("trust-ws");
        assert!(!trust_workspace_local_extensions(&cfg));

        std::fs::create_dir_all(root.join(".vscode")).unwrap();
        std::fs::write(
            root.join(".vscode/settings.json"),
            r#"{ "bucode.extensions.trustWorkspaceLocal": true }"#,
        )
        .unwrap();
        assert!(
            !trust_workspace_local_extensions(&cfg),
            "workspace settings must not trust workspace extensions"
        );

        std::fs::create_dir_all(cfg.join("User")).unwrap();
        std::fs::write(
            cfg.join("User/settings.json"),
            r#"{ "bucode.extensions.trustWorkspaceLocal": false }"#,
        )
        .unwrap();
        assert!(!trust_workspace_local_extensions(&cfg));
        std::fs::write(
            cfg.join("User/settings.json"),
            r#"{ "bucode.extensions.trustWorkspaceLocal": true }"#,
        )
        .unwrap();
        assert!(trust_workspace_local_extensions(&cfg));
        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn explorer_incremental_naming_parses_valid_and_warns_invalid() {
        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({ "explorer.incrementalNaming": "smart" }),
            &mut warnings,
        );
        assert_eq!(s.explorer_incremental_naming, IncrementalNaming::Smart);
        assert!(warnings.is_empty());

        let s = Settings::from_value(
            &serde_json::json!({ "explorer.incrementalNaming": "disabled" }),
            &mut warnings,
        );
        assert_eq!(s.explorer_incremental_naming, IncrementalNaming::Disabled);

        let s = Settings::from_value(
            &serde_json::json!({ "explorer.incrementalNaming": "bogus" }),
            &mut warnings,
        );
        assert_eq!(s.explorer_incremental_naming, IncrementalNaming::Simple);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("explorer.incrementalNaming")),
            "{warnings:?}"
        );
    }

    #[test]
    fn oversized_settings_files_are_rejected() {
        let dir = temp_dir("oversized");
        std::fs::create_dir_all(dir.join("User")).unwrap();
        let path = user_settings_path(&dir);
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_SETTINGS_BYTES + 1).unwrap();
        drop(file);
        let (s, warnings) = Settings::load(&dir, None);
        assert_eq!(s.auto_save_delay_ms, 1000);
        assert!(
            warnings.iter().any(|w| w.contains("exceeds")),
            "{warnings:?}"
        );
        let err = write_user_setting(&dir, "theme", Value::String("Dark".into())).unwrap_err();
        assert!(err.contains("exceeds"), "{err}");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            MAX_SETTINGS_BYTES + 1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
