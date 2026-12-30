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
/// Upper bound on configured ruler columns accepted from settings; extra
/// entries are ignored so a pathological ruler list cannot slow rendering.
pub const MAX_RULERS: usize = 64;

/// `editor.renderWhitespace`: which whitespace characters are drawn with
/// visible glyphs in the editor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenderWhitespace {
    #[default]
    None,
    Boundary,
    Selection,
    Trailing,
    All,
}

impl RenderWhitespace {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "boundary" => Some(Self::Boundary),
            "selection" => Some(Self::Selection),
            "trailing" => Some(Self::Trailing),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

/// `editor.cursorSmoothCaretAnimation`: smooth carets on moves. `Explicit`
/// animates cursor moves only (not typing); `On` animates every move.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorSmoothCaretAnimation {
    #[default]
    Off,
    Explicit,
    On,
}

impl CursorSmoothCaretAnimation {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "false" => Some(Self::Off),
            "explicit" => Some(Self::Explicit),
            "on" | "true" => Some(Self::On),
            _ => None,
        }
    }
}

/// `editor.minimap.size`: how the minimap scales to its viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MinimapSize {
    #[default]
    Proportional,
    Fit,
    None,
}

impl MinimapSize {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "proportional" => Some(Self::Proportional),
            "fit" => Some(Self::Fit),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

/// `editor.minimap.showSlider`: when the viewport slider is visible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MinimapShowSlider {
    Always,
    #[default]
    MouseOver,
    Never,
}

impl MinimapShowSlider {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "always" => Some(Self::Always),
            "mouseover" => Some(Self::MouseOver),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

/// `editor.guides.bracketPairs`: whether vertical guides connect matching
/// bracket pairs. VS Code accepts a bool or `"active"` (only the pair around
/// the cursor).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BracketPairGuides {
    #[default]
    Off,
    Active,
    All,
}

impl BracketPairGuides {
    pub fn parse(value: &Value) -> Option<Self> {
        match value {
            Value::Bool(true) => Some(Self::All),
            Value::Bool(false) => Some(Self::Off),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "active" => Some(Self::Active),
                "true" | "all" | "always" => Some(Self::All),
                "false" | "off" | "never" => Some(Self::Off),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Parse `editor.rulers`: a list of 1-based column numbers or `{ "column": N }`
/// objects (VS Code also allows an optional `color`, which is ignored here).
/// Invalid entries are reported and dropped; the result is deduplicated,
/// sorted, and capped at [`MAX_RULERS`].
fn parse_rulers(v: &Value, key: &str, warnings: &mut Vec<String>) -> Vec<u32> {
    let Some(items) = v.as_array() else {
        warnings.push(format!(
            "{key}: expected an array of column numbers or {{ column }} objects"
        ));
        return Vec::new();
    };
    let mut cols = Vec::with_capacity(items.len().min(MAX_RULERS));
    for item in items {
        let col = match item {
            Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
            Value::Object(map) => map
                .get("column")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok()),
            _ => None,
        };
        match col {
            Some(c) if c >= 1 => cols.push(c),
            _ => warnings.push(format!(
                "{key}: expected 1-based column numbers or {{ \"column\": N }} objects"
            )),
        }
    }
    cols.sort_unstable();
    cols.dedup();
    if cols.len() > MAX_RULERS {
        warnings.push(format!(
            "{key}: more than {MAX_RULERS} rulers configured; extra entries ignored"
        ));
        cols.truncate(MAX_RULERS);
    }
    cols
}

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
    /// `editor.minimap.size`: minimap scaling mode.
    pub minimap_size: MinimapSize,
    /// `editor.minimap.showSlider`: when the viewport slider shows.
    pub minimap_show_slider: MinimapShowSlider,
    /// `editor.minimap.renderCharacters`: draw characters as bars (false
    /// renders block blocks only, which already compactly shows structure).
    pub minimap_render_characters: bool,
    /// `editor.guides.indentation`: draw vertical indentation guides.
    pub indent_guides: bool,
    /// `editor.guides.highlightActiveIndentation`: highlight the active
    /// indentation guide (VS Code also accepts `"always"`/`"lag"`).
    pub highlight_active_indent: bool,
    /// `editor.rulers`: 1-based vertical ruler columns.
    pub rulers: Vec<u32>,
    /// `editor.renderWhitespace`: whitespace glyph rendering mode.
    pub render_whitespace: RenderWhitespace,
    /// `editor.scrollBeyondLastLine`: allow scrolling past the last line.
    pub scroll_beyond_last_line: bool,
    /// `editor.cursorSurroundingLines`: minimum lines kept visible above and
    /// below the cursor.
    pub cursor_surrounding_lines: u32,
    /// `editor.guides.bracketPairs`: draw guides connecting bracket pairs.
    pub bracket_pair_guides: BracketPairGuides,
    /// `editor.bracketPairColorization.enabled`: color matching brackets by
    /// nesting depth.
    pub bracket_pair_colorization: bool,
    /// `editor.stickyScroll.enabled`: pin enclosing scope headers at the top
    /// of the editor viewport.
    pub sticky_scroll: bool,
    /// `editor.stickyScroll.maxLineCount`: maximum pinned headers.
    pub sticky_scroll_max_lines: u32,
    /// `editor.cursorSmoothCaretAnimation`: animate caret movement.
    pub cursor_smooth_caret_animation: CursorSmoothCaretAnimation,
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
            minimap_size: MinimapSize::Proportional,
            minimap_show_slider: MinimapShowSlider::MouseOver,
            minimap_render_characters: true,
            indent_guides: true,
            highlight_active_indent: true,
            rulers: Vec::new(),
            render_whitespace: RenderWhitespace::None,
            scroll_beyond_last_line: true,
            cursor_surrounding_lines: 0,
            bracket_pair_guides: BracketPairGuides::Off,
            bracket_pair_colorization: true,
            sticky_scroll: true,
            sticky_scroll_max_lines: 5,
            cursor_smooth_caret_animation: CursorSmoothCaretAnimation::Off,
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

    /// Resolve `editor.rulers` for a language override. Returns `None` when
    /// the language does not define a valid ruler list.
    pub fn language_rulers(&self, language_id: &str) -> Option<Vec<u32>> {
        let value = self.language_value(language_id, "editor.rulers")?;
        if !value.is_array() {
            return None;
        }
        let mut warnings = Vec::new();
        Some(parse_rulers(value, "editor.rulers", &mut warnings))
    }

    /// Resolve `editor.renderWhitespace` for a language override.
    pub fn language_render_whitespace(&self, language_id: &str) -> Option<RenderWhitespace> {
        self.language_value(language_id, "editor.renderWhitespace")?
            .as_str()
            .and_then(RenderWhitespace::parse)
    }

    /// Resolve `editor.cursorSmoothCaretAnimation` for a language override.
    pub fn language_cursor_smooth_caret_animation(
        &self,
        language_id: &str,
    ) -> Option<CursorSmoothCaretAnimation> {
        self.language_value(language_id, "editor.cursorSmoothCaretAnimation")?
            .as_str()
            .and_then(CursorSmoothCaretAnimation::parse)
    }

    /// Resolve `editor.minimap.size` for a language override.
    pub fn language_minimap_size(&self, language_id: &str) -> Option<MinimapSize> {
        self.language_value(language_id, "editor.minimap.size")?
            .as_str()
            .and_then(MinimapSize::parse)
    }

    /// Resolve `editor.guides.bracketPairs` for a language override.
    pub fn language_bracket_pair_guides(&self, language_id: &str) -> Option<BracketPairGuides> {
        BracketPairGuides::parse(self.language_value(language_id, "editor.guides.bracketPairs")?)
    }

    /// Resolve a non-negative integer override for a language.
    pub fn language_u32(&self, language_id: &str, key: &str) -> Option<u32> {
        let value = self.language_value(language_id, key)?;
        value
            .as_u64()
            .map(|n| u32::try_from(n).unwrap_or(u32::MAX).min(1000))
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
        if let Some(val) = Self::lookup(v, &["editor.minimap.size"]) {
            match val.as_str().and_then(MinimapSize::parse) {
                Some(size) => self.minimap_size = size,
                None => warnings.push(
                    "editor.minimap.size: expected \"proportional\", \"fit\", or \"none\"".into(),
                ),
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.minimap.showSlider"]) {
            match val.as_str().and_then(MinimapShowSlider::parse) {
                Some(show) => self.minimap_show_slider = show,
                None => warnings.push(
                    "editor.minimap.showSlider: expected \"always\", \"mouseover\", or \"never\"".into(),
                ),
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.minimap.renderCharacters"]) {
            if let Some(b) = val.as_bool() {
                self.minimap_render_characters = b;
            } else {
                warnings.push("editor.minimap.renderCharacters: expected a bool".into());
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.cursorSmoothCaretAnimation"]) {
            match val.as_str().and_then(CursorSmoothCaretAnimation::parse) {
                Some(mode) => self.cursor_smooth_caret_animation = mode,
                None => warnings.push(
                    "editor.cursorSmoothCaretAnimation: expected \"off\", \"explicit\", or \"on\"".into(),
                ),
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.guides.indentation"]) {
            if let Some(b) = val.as_bool() {
                self.indent_guides = b;
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.guides.highlightActiveIndentation"]) {
            match val {
                Value::Bool(b) => self.highlight_active_indent = *b,
                Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "always" | "true" | "lag" => self.highlight_active_indent = true,
                    "false" | "never" => self.highlight_active_indent = false,
                    _ => warnings.push(
                        "editor.guides.highlightActiveIndentation: expected bool, \"always\", \"lag\", or \"false\"".into(),
                    ),
                },
                _ => warnings.push(
                    "editor.guides.highlightActiveIndentation: expected bool or string".into(),
                ),
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.rulers"]) {
            self.rulers = parse_rulers(val, "editor.rulers", warnings);
        }
        if let Some(val) = Self::lookup(v, &["editor.renderWhitespace"]) {
            match val.as_str().and_then(RenderWhitespace::parse) {
                Some(mode) => self.render_whitespace = mode,
                None => warnings.push(
                    "editor.renderWhitespace: expected \"none\", \"boundary\", \"selection\", \"trailing\", or \"all\""
                        .into(),
                ),
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.scrollBeyondLastLine"]) {
            if let Some(b) = val.as_bool() {
                self.scroll_beyond_last_line = b;
            } else {
                warnings.push("editor.scrollBeyondLastLine: expected a bool".into());
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.cursorSurroundingLines"]) {
            match val.as_u64() {
                Some(n) => self.cursor_surrounding_lines = u32::try_from(n).unwrap_or(u32::MAX).min(1000),
                None => warnings.push(
                    "editor.cursorSurroundingLines: expected a non-negative number".into(),
                ),
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.guides.bracketPairs"]) {
            match BracketPairGuides::parse(val) {
                Some(mode) => self.bracket_pair_guides = mode,
                None => warnings.push(
                    "editor.guides.bracketPairs: expected bool or \"active\"".into(),
                ),
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.bracketPairColorization.enabled"]) {
            if let Some(b) = val.as_bool() {
                self.bracket_pair_colorization = b;
            } else {
                warnings.push(
                    "editor.bracketPairColorization.enabled: expected a bool".into(),
                );
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.stickyScroll.enabled"]) {
            if let Some(b) = val.as_bool() {
                self.sticky_scroll = b;
            } else {
                warnings.push("editor.stickyScroll.enabled: expected a bool".into());
            }
        }
        if let Some(val) = Self::lookup(v, &["editor.stickyScroll.maxLineCount"]) {
            match val.as_u64() {
                Some(n) if n >= 1 => self.sticky_scroll_max_lines = u32::try_from(n).unwrap_or(20).min(20),
                _ => warnings.push(
                    "editor.stickyScroll.maxLineCount: expected a positive number".into(),
                ),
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
    ("editor.minimap.size", &["editor.minimap.size"]),
    ("editor.minimap.showSlider", &["editor.minimap.showSlider"]),
    (
        "editor.minimap.renderCharacters",
        &["editor.minimap.renderCharacters"],
    ),
    (
        "editor.guides.indentation",
        &["editor.guides.indentation"],
    ),
    (
        "editor.guides.highlightActiveIndentation",
        &["editor.guides.highlightActiveIndentation"],
    ),
    ("editor.rulers", &["editor.rulers"]),
    ("editor.renderWhitespace", &["editor.renderWhitespace"]),
    (
        "editor.scrollBeyondLastLine",
        &["editor.scrollBeyondLastLine"],
    ),
    (
        "editor.cursorSurroundingLines",
        &["editor.cursorSurroundingLines"],
    ),
    (
        "editor.guides.bracketPairs",
        &["editor.guides.bracketPairs"],
    ),
    (
        "editor.bracketPairColorization.enabled",
        &["editor.bracketPairColorization.enabled"],
    ),
    (
        "editor.stickyScroll.enabled",
        &["editor.stickyScroll.enabled"],
    ),
    (
        "editor.stickyScroll.maxLineCount",
        &["editor.stickyScroll.maxLineCount"],
    ),
    (
        "editor.cursorSmoothCaretAnimation",
        &["editor.cursorSmoothCaretAnimation"],
    ),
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
    fn indent_guide_settings_parse_bool_and_vscode_string_modes() {
        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.guides.indentation": false,
                "editor.guides.highlightActiveIndentation": "lag",
                "[rust]": { "editor.guides.indentation": true },
            }),
            &mut warnings,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!s.indent_guides);
        assert!(s.highlight_active_indent);
        assert_eq!(s.language_bool("rust", "editor.guides.indentation"), Some(true));

        for (raw, expected) in [
            (serde_json::json!("always"), true),
            (serde_json::json!("true"), true),
            (serde_json::json!("false"), false),
            (serde_json::json!("never"), false),
            (serde_json::json!(false), false),
            (serde_json::json!(true), true),
        ] {
            let mut warnings = Vec::new();
            let s = Settings::from_value(
                &serde_json::json!({ "editor.guides.highlightActiveIndentation": raw }),
                &mut warnings,
            );
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(s.highlight_active_indent, expected);
        }

        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({ "editor.guides.highlightActiveIndentation": "sometimes" }),
            &mut warnings,
        );
        assert!(s.highlight_active_indent);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("highlightActiveIndentation")),
            "{warnings:?}"
        );
    }

    #[test]
    fn rulers_and_render_whitespace_parse_vscode_forms() {
        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.rulers": [80, 120, { "column": 60 }, { "column": 80, "color": "#ff0000" }],
                "editor.renderWhitespace": "boundary",
                "[rust]": {
                    "editor.rulers": [{ "column": 40 }],
                    "editor.renderWhitespace": "trailing"
                }
            }),
            &mut warnings,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(s.rulers, vec![60, 80, 120]);
        assert_eq!(s.render_whitespace, RenderWhitespace::Boundary);
        assert_eq!(s.language_rulers("rust"), Some(vec![40]));
        assert_eq!(s.language_rulers("RUST"), Some(vec![40]));
        assert_eq!(
            s.language_render_whitespace("rust"),
            Some(RenderWhitespace::Trailing)
        );
        assert_eq!(s.language_rulers("python"), None);
        assert_eq!(s.language_render_whitespace("python"), None);

        for (raw, mode) in [
            ("none", RenderWhitespace::None),
            ("boundary", RenderWhitespace::Boundary),
            ("selection", RenderWhitespace::Selection),
            ("trailing", RenderWhitespace::Trailing),
            ("all", RenderWhitespace::All),
            (" ALL ", RenderWhitespace::All),
        ] {
            let mut warnings = Vec::new();
            let s = Settings::from_value(
                &serde_json::json!({ "editor.renderWhitespace": raw }),
                &mut warnings,
            );
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(s.render_whitespace, mode);
        }

        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.rulers": [0, -4, "80", { "foo": 1 }, 10],
                "editor.renderWhitespace": "sometimes"
            }),
            &mut warnings,
        );
        assert_eq!(s.rulers, vec![10]);
        assert_eq!(s.render_whitespace, RenderWhitespace::None);
        assert!(
            warnings.iter().any(|w| w.contains("editor.rulers")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("editor.renderWhitespace")),
            "{warnings:?}"
        );

        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({ "editor.rulers": 80 }),
            &mut warnings,
        );
        assert!(s.rulers.is_empty());
        assert!(warnings.iter().any(|w| w.contains("editor.rulers")));

        let many: Vec<u32> = (1..=(MAX_RULERS as u32 + 5)).collect();
        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({ "editor.rulers": many }),
            &mut warnings,
        );
        assert_eq!(s.rulers.len(), MAX_RULERS);
        assert!(
            warnings.iter().any(|w| w.contains(MAX_RULERS.to_string().as_str())),
            "{warnings:?}"
        );
    }

    #[test]
    fn scroll_settings_parse_with_language_overrides() {
        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.scrollBeyondLastLine": false,
                "editor.cursorSurroundingLines": 3,
                "[rust]": {
                    "editor.scrollBeyondLastLine": true,
                    "editor.cursorSurroundingLines": 5
                }
            }),
            &mut warnings,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!s.scroll_beyond_last_line);
        assert_eq!(s.cursor_surrounding_lines, 3);
        assert_eq!(s.language_bool("rust", "editor.scrollBeyondLastLine"), Some(true));
        assert_eq!(s.language_u32("rust", "editor.cursorSurroundingLines"), Some(5));
        assert_eq!(s.language_u32("python", "editor.cursorSurroundingLines"), None);

        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.scrollBeyondLastLine": "sometimes",
                "editor.cursorSurroundingLines": -2
            }),
            &mut warnings,
        );
        assert!(s.scroll_beyond_last_line);
        assert_eq!(s.cursor_surrounding_lines, 0);
        assert!(warnings.iter().any(|w| w.contains("editor.scrollBeyondLastLine")));
        assert!(warnings.iter().any(|w| w.contains("editor.cursorSurroundingLines")));
    }

    #[test]
    fn bracket_pair_settings_parse_vscode_forms() {
        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.guides.bracketPairs": "active",
                "editor.bracketPairColorization.enabled": false,
                "[rust]": {
                    "editor.guides.bracketPairs": true
                }
            }),
            &mut warnings,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(s.bracket_pair_guides, BracketPairGuides::Active);
        assert!(!s.bracket_pair_colorization);
        assert_eq!(
            s.language_bracket_pair_guides("rust"),
            Some(BracketPairGuides::All)
        );
        assert_eq!(
            s.language_bracket_pair_guides("RUST"),
            Some(BracketPairGuides::All)
        );
        assert_eq!(s.language_bracket_pair_guides("python"), None);

        for (value, mode) in [
            (serde_json::json!(false), BracketPairGuides::Off),
            (serde_json::json!(true), BracketPairGuides::All),
            (serde_json::json!("active"), BracketPairGuides::Active),
            (serde_json::json!("never"), BracketPairGuides::Off),
        ] {
            let mut warnings = Vec::new();
            let s = Settings::from_value(
                &serde_json::json!({ "editor.guides.bracketPairs": value }),
                &mut warnings,
            );
            assert!(warnings.is_empty(), "{warnings:?}");
            assert_eq!(s.bracket_pair_guides, mode);
        }

        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.guides.bracketPairs": "sometimes",
                "editor.bracketPairColorization.enabled": 1
            }),
            &mut warnings,
        );
        assert_eq!(s.bracket_pair_guides, BracketPairGuides::Off);
        assert!(s.bracket_pair_colorization);
        assert!(warnings.iter().any(|w| w.contains("editor.guides.bracketPairs")));
        assert!(warnings
            .iter()
            .any(|w| w.contains("editor.bracketPairColorization.enabled")));
    }

    #[test]
    fn sticky_scroll_settings_parse_with_language_overrides() {
        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.stickyScroll.enabled": false,
                "editor.stickyScroll.maxLineCount": 3,
                "[rust]": {
                    "editor.stickyScroll.enabled": true,
                    "editor.stickyScroll.maxLineCount": 8
                }
            }),
            &mut warnings,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!s.sticky_scroll);
        assert_eq!(s.sticky_scroll_max_lines, 3);
        assert_eq!(s.language_bool("rust", "editor.stickyScroll.enabled"), Some(true));
        assert_eq!(s.language_u32("rust", "editor.stickyScroll.maxLineCount"), Some(8));

        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.stickyScroll.enabled": "yes",
                "editor.stickyScroll.maxLineCount": 0
            }),
            &mut warnings,
        );
        assert!(s.sticky_scroll);
        assert_eq!(s.sticky_scroll_max_lines, 5);
        assert!(warnings.iter().any(|w| w.contains("editor.stickyScroll.enabled")));
        assert!(warnings
            .iter()
            .any(|w| w.contains("editor.stickyScroll.maxLineCount")));
    }

    #[test]
    fn minimap_and_caret_settings_parse_with_language_overrides() {
        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.minimap.size": "fit",
                "editor.minimap.showSlider": "never",
                "editor.minimap.renderCharacters": false,
                "editor.cursorSmoothCaretAnimation": "explicit",
                "[rust]": {
                    "editor.minimap.size": "none",
                    "editor.cursorSmoothCaretAnimation": "on"
                }
            }),
            &mut warnings,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(s.minimap_size, MinimapSize::Fit);
        assert_eq!(s.minimap_show_slider, MinimapShowSlider::Never);
        assert!(!s.minimap_render_characters);
        assert_eq!(
            s.cursor_smooth_caret_animation,
            CursorSmoothCaretAnimation::Explicit
        );
        assert_eq!(s.language_minimap_size("rust"), Some(MinimapSize::None));
        assert_eq!(
            s.language_cursor_smooth_caret_animation("rust"),
            Some(CursorSmoothCaretAnimation::On)
        );
        assert_eq!(s.language_minimap_size("python"), None);

        for (raw, size) in [
            ("proportional", MinimapSize::Proportional),
            ("fit", MinimapSize::Fit),
            ("none", MinimapSize::None),
        ] {
            assert_eq!(MinimapSize::parse(raw), Some(size));
        }
        for (raw, slider) in [
            ("always", MinimapShowSlider::Always),
            ("mouseover", MinimapShowSlider::MouseOver),
            ("never", MinimapShowSlider::Never),
        ] {
            assert_eq!(MinimapShowSlider::parse(raw), Some(slider));
        }
        for (raw, caret) in [
            ("off", CursorSmoothCaretAnimation::Off),
            ("explicit", CursorSmoothCaretAnimation::Explicit),
            ("on", CursorSmoothCaretAnimation::On),
        ] {
            assert_eq!(CursorSmoothCaretAnimation::parse(raw), Some(caret));
        }

        let mut warnings = Vec::new();
        let s = Settings::from_value(
            &serde_json::json!({
                "editor.minimap.size": "huge",
                "editor.minimap.showSlider": "sometimes",
                "editor.minimap.renderCharacters": 1,
                "editor.cursorSmoothCaretAnimation": "fast"
            }),
            &mut warnings,
        );
        assert_eq!(s.minimap_size, MinimapSize::Proportional);
        assert_eq!(s.minimap_show_slider, MinimapShowSlider::MouseOver);
        assert!(s.minimap_render_characters);
        assert_eq!(
            s.cursor_smooth_caret_animation,
            CursorSmoothCaretAnimation::Off
        );
        assert_eq!(warnings.len(), 4, "{warnings:?}");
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
