//! Color themes and file icon themes.
//!
//! Color themes are plain CSS custom-property maps applied to the workbench
//! root, plus a base [`Theme`] class (dark/light/high-contrast). Built-in
//! themes cover the original three looks and a handful of popular palettes;
//! extension-contributed VS Code theme JSON files are parsed with the same
//! model.
//!
//! Icon themes follow the VS Code `contributes.iconThemes` JSON shape:
//! `iconDefinitions`, `file`, `folder`, `folderExpanded`, `fileExtensions`,
//! `fileNames`, `languageIds`, `folderNames` and `folderNamesExpanded`.
//! Icons can be SVG/PNG files or font characters.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::Value;

use super::settings::Theme;

/// A resolved color theme: base class, display label and CSS variable values
/// (keys are custom-property names without the leading `--`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LazyColorTheme {
    pub(crate) root: PathBuf,
    pub(crate) extension_id: String,
    pub(crate) contribution_label: String,
    pub(crate) fallback_label: String,
    pub(crate) ui_theme: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColorTheme {
    pub id: String,
    pub label: String,
    pub kind: Theme,
    pub vars: BTreeMap<String, String>,
    pub path: Option<PathBuf>,
    pub is_builtin: bool,
    /// CSS declaration block built once from `vars`; clones share the string.
    css_cache: Arc<str>,
    /// Metadata kept by extension placeholders until their JSON file is read.
    lazy: Option<LazyColorTheme>,
}

impl ColorTheme {
    fn with_vars(
        id: String,
        label: String,
        kind: Theme,
        vars: BTreeMap<String, String>,
        path: Option<PathBuf>,
        is_builtin: bool,
    ) -> Self {
        let css_cache = render_theme_css(&vars);
        Self {
            id,
            label,
            kind,
            vars,
            path,
            is_builtin,
            css_cache,
            lazy: None,
        }
    }

    /// A contribution placeholder shown in theme pickers without reading its
    /// JSON file until it is applied or previewed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn unloaded(
        id: String,
        label: String,
        kind: Theme,
        path: PathBuf,
        root: PathBuf,
        extension_id: String,
        contribution_label: String,
        fallback_label: String,
        ui_theme: Option<String>,
    ) -> Self {
        Self {
            id,
            label,
            kind,
            vars: BTreeMap::new(),
            path: Some(path),
            is_builtin: false,
            css_cache: Arc::from(""),
            lazy: Some(LazyColorTheme {
                root,
                extension_id,
                contribution_label,
                fallback_label,
                ui_theme,
            }),
        }
    }

    pub(crate) fn is_unloaded(&self) -> bool {
        self.lazy.is_some()
    }

    pub(crate) fn lazy_meta(&self) -> Option<&LazyColorTheme> {
        self.lazy.as_ref()
    }

    /// Apply manifest metadata (uiTheme hint and display label) to a theme
    /// loaded from a contributed file.
    pub(crate) fn apply_contribution(mut self, meta: &LazyColorTheme) -> Self {
        if let Some(kind) = theme_kind_for_ui_theme(meta.ui_theme.as_deref()) {
            self.kind = kind;
        }
        if !meta.contribution_label.is_empty() && !meta.contribution_label.starts_with('%') {
            self.label = meta.contribution_label.clone();
        }
        self.lazy = None;
        self
    }

    /// CSS declaration block for this theme, suitable for `.style(...)` on
    /// the workbench root element.
    pub fn css(&self) -> &str {
        &self.css_cache
    }

    /// CSS-safe class suffix for the theme.
    pub fn slug(&self) -> String {
        slugify(&self.label)
    }
}

/// One icon definition from an icon theme.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IconDefinition {
    pub icon_path: Option<PathBuf>,
    /// Optional foreground-mask image layered over `icon_path` (or used
    /// alone) in VS Code icon themes.
    pub icon_mask_path: Option<PathBuf>,
    pub font_character: Option<String>,
    pub font_color: Option<String>,
    pub font_size: Option<String>,
    pub font_family: Option<String>,
    /// Validated icon path string for the UI, populated once when the theme
    /// loads so rendering does not stat the file per frame.
    pub(crate) icon_path_css: Option<String>,
    pub(crate) icon_mask_path_css: Option<String>,
    /// Precomputed CSS declaration text for a renderable glyph; `None` when
    /// the glyph needs an unbundled custom icon font or is empty.
    pub(crate) glyph_style: Option<String>,
}

impl IconDefinition {
    pub fn has_visual(&self) -> bool {
        self.icon_path.is_some()
            || self.icon_mask_path.is_some()
            || self.font_character.is_some()
    }
}

/// Icon fonts bundled with bucode and registered in `app::load_fonts`.
fn bundled_font_family(family: &str) -> bool {
    matches!(family, "seti" | "codicon")
}

/// Validate a CSS color from an untrusted icon theme before it is embedded
/// into a declaration block. Only hex, rgb/hsl functions and color keywords
/// are accepted; declaration separators and URLs are rejected.
fn sanitize_css_color(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 64 {
        return None;
    }
    if let Some(hex) = value.strip_prefix('#') {
        let valid = matches!(hex.len(), 3 | 4 | 6 | 8)
            && hex.bytes().all(|b| b.is_ascii_hexdigit());
        return valid.then(|| value.to_string());
    }
    let lower = value.to_ascii_lowercase();
    for prefix in ["rgb(", "rgba(", "hsl(", "hsla("] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let Some(inner) = rest.strip_suffix(')') else {
                return None;
            };
            let valid = !inner.is_empty()
                && inner.len() <= 56
                && inner.bytes().all(|b| {
                    b.is_ascii_digit()
                        || matches!(b, b'.' | b',' | b'%' | b' ' | b'/' | b'+' | b'-')
                });
            return valid.then(|| value.to_string());
        }
    }
    if lower.len() <= 24 && lower.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Some(value.to_string());
    }
    None
}

/// Validate a CSS font-size token from an untrusted icon theme. It is only
/// emitted as a declaration value, so restrict it to dimension/keyword
/// characters and reject separators, URLs and other functions.
fn sanitize_css_font_size(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 24 {
        return None;
    }
    let valid = value.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'.' | b'%' | b'+' | b'-')
    });
    (valid && value.bytes().any(|b| b.is_ascii_digit() || b.is_ascii_alphabetic()))
        .then(|| value.to_string())
}

fn build_icon_definition(
    icon_path: Option<PathBuf>,
    icon_mask_path: Option<PathBuf>,
    font_character: Option<String>,
    font_color: Option<String>,
    font_size: Option<String>,
    font_family: Option<String>,
) -> IconDefinition {
    let existing = |path: &PathBuf| {
        path.is_file()
            .then(|| path.to_string_lossy().into_owned())
    };
    let icon_path_css = icon_path.as_ref().and_then(existing);
    let icon_mask_path_css = icon_mask_path.as_ref().and_then(existing);
    let font_color = font_color.and_then(|color| sanitize_css_color(&color));
    let font_size = font_size.and_then(|size| sanitize_css_font_size(&size));
    let glyph_style = font_character.as_deref().and_then(|glyph| {
        if glyph.is_empty() {
            return None;
        }
        match font_family.as_deref() {
            Some(family) if !bundled_font_family(family) => return None,
            None
                if glyph
                    .chars()
                    .all(|c| ('\u{e000}'..='\u{f8ff}').contains(&c) || c.is_control()) =>
            {
                return None;
            }
            _ => {}
        }
        let mut style = String::from("color: ");
        style.push_str(font_color.as_deref().unwrap_or("#cccccc"));
        style.push(';');
        if let Some(family) = font_family.as_deref() {
            style.push_str("font-family: ");
            style.push_str(family);
            style.push(';');
        }
        if let Some(size) = font_size.as_deref() {
            style.push_str("font-size: ");
            style.push_str(size);
            style.push(';');
        } else if font_family.as_deref() == Some("seti") {
            style.push_str("font-size: 16px;");
        }
        if font_family.as_deref() == Some("seti") {
            style.push_str("font-weight: normal;");
        }
        Some(style)
    });
    IconDefinition {
        icon_path,
        icon_mask_path,
        font_character,
        font_color,
        font_size,
        font_family,
        icon_path_css,
        icon_mask_path_css,
        glyph_style,
    }
}

const ICON_FILE_CACHE_SLOTS: usize = 128;

struct FileLookupEntry {
    name: Box<str>,
    language_id: Option<Box<str>>,
    definition_id: Option<Box<str>>,
}

/// Small direct-mapped cache for `IconTheme::file_definition` keyed by exact
/// file name and language id. Allocated lazily and bounded to one slot per
/// hash bucket; cloned themes start with an empty cache.
struct FileLookupCache {
    slots: Mutex<Option<Box<[Option<FileLookupEntry>; ICON_FILE_CACHE_SLOTS]>>>,
}

impl Default for FileLookupCache {
    fn default() -> Self {
        Self {
            slots: Mutex::new(None),
        }
    }
}

impl std::fmt::Debug for FileLookupCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileLookupCache")
    }
}

impl Clone for FileLookupCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl PartialEq for FileLookupCache {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for FileLookupCache {}

impl FileLookupCache {
    fn slot_index(name: &str, language_id: Option<&str>) -> usize {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for &byte in name.as_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        if let Some(language) = language_id {
            for &byte in language.as_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        (hash as usize) & (ICON_FILE_CACHE_SLOTS - 1)
    }

    fn lookup<'a>(
        &self,
        name: &str,
        language_id: Option<&str>,
        definitions: &'a BTreeMap<String, IconDefinition>,
    ) -> Option<Option<&'a IconDefinition>> {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entries = slots.as_ref()?;
        let entry = entries[Self::slot_index(name, language_id)].as_ref()?;
        if entry.name.as_ref() != name || entry.language_id.as_deref() != language_id {
            return None;
        }
        Some(
            entry
                .definition_id
                .as_deref()
                .and_then(|id| definitions.get(id))
                .filter(|definition| definition.has_visual()),
        )
    }

    fn store(&self, name: &str, language_id: Option<&str>, definition_id: Option<&str>) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entries = slots.get_or_insert_with(|| Box::new(std::array::from_fn(|_| None)));
        let index = Self::slot_index(name, language_id);
        entries[index] = Some(FileLookupEntry {
            name: name.into(),
            language_id: language_id.map(Into::into),
            definition_id: definition_id.map(Into::into),
        });
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LazyIconTheme {
    pub(crate) path: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) extension_id: String,
    pub(crate) contribution_label: String,
    pub(crate) fallback_label: String,
}

/// Resolved icon theme. Association maps store icon definition ids.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IconTheme {
    pub id: String,
    pub label: String,
    pub is_builtin: bool,
    /// Built-in classic theme flag (kept for settings/tests compatibility; it
    /// now renders the bundled Seti font icons).
    pub builtin_badges: bool,
    /// Theme-level `usesCurrentColor`: render `iconPath` itself as a mask
    /// filled with the current foreground color.
    pub uses_current_color: bool,
    pub definitions: BTreeMap<String, IconDefinition>,
    pub file: Option<String>,
    pub folder: Option<String>,
    pub folder_expanded: Option<String>,
    pub file_extensions: BTreeMap<String, String>,
    pub file_names: BTreeMap<String, String>,
    pub language_ids: BTreeMap<String, String>,
    pub folder_names: BTreeMap<String, String>,
    pub folder_names_expanded: BTreeMap<String, String>,
    file_cache: FileLookupCache,
    /// Metadata kept by extension placeholders until their JSON file is read.
    lazy: Option<LazyIconTheme>,
}

impl IconTheme {
    /// A contribution placeholder shown in theme pickers without reading its
    /// JSON file until it is applied or previewed.
    pub(crate) fn unloaded(
        id: String,
        label: String,
        path: PathBuf,
        root: PathBuf,
        extension_id: String,
        contribution_label: String,
        fallback_label: String,
    ) -> Self {
        Self {
            id,
            label,
            is_builtin: false,
            lazy: Some(LazyIconTheme {
                path,
                root,
                extension_id,
                contribution_label,
                fallback_label,
            }),
            ..Default::default()
        }
    }

    pub(crate) fn is_unloaded(&self) -> bool {
        self.lazy.is_some()
    }

    pub(crate) fn lazy_meta(&self) -> Option<&LazyIconTheme> {
        self.lazy.as_ref()
    }

    pub(crate) fn apply_contribution(mut self, meta: &LazyIconTheme) -> Self {
        if !meta.contribution_label.is_empty() && !meta.contribution_label.starts_with('%') {
            self.label = meta.contribution_label.clone();
        }
        self.lazy = None;
        self
    }

    pub fn definition(&self, id: &str) -> Option<&IconDefinition> {
        self.definitions.get(id).filter(|d| d.has_visual())
    }

    /// Icon definition for a file, in VS Code precedence order: exact file
    /// name, longest extension suffix, language id, then the default file icon.
    pub fn file_definition(&self, name: &str, language_id: Option<&str>) -> Option<&IconDefinition> {
        if let Some(cached) = self.file_cache.lookup(name, language_id, &self.definitions) {
            return cached;
        }
        let mut matched_id: Option<&str> = None;
        if let Some(id) = self.file_names.get(name) {
            if self.definition(id).is_some() {
                matched_id = Some(id);
            }
        }
        if matched_id.is_none() && name.bytes().any(|b| b.is_ascii_uppercase()) {
            let lower_name = name.to_ascii_lowercase();
            if let Some(id) = self.file_names.get(lower_name.as_str()) {
                if self.definition(id).is_some() {
                    matched_id = Some(id);
                }
            }
        }
        if matched_id.is_none() {
            let lower = name.to_ascii_lowercase();
            let mut extension_id = if lower.is_empty() {
                None
            } else {
                self.file_extensions.get(lower.as_str()).map(String::as_str)
            };
            if extension_id.is_none() {
                for (index, byte) in lower.bytes().enumerate() {
                    if byte != b'.' || index + 1 >= lower.len() {
                        continue;
                    }
                    if let Some(id) = self.file_extensions.get(&lower[index + 1..]) {
                        extension_id = Some(id);
                        break;
                    }
                }
            }
            if let Some(id) = extension_id {
                if self.definition(id).is_some() {
                    matched_id = Some(id);
                }
            }
        }
        if matched_id.is_none() {
            if let Some(language) = language_id {
                if let Some(id) = self.language_ids.get(language) {
                    if self.definition(id).is_some() {
                        matched_id = Some(id);
                    }
                }
            }
        }
        if matched_id.is_none() {
            if let Some(id) = self.file.as_deref() {
                if self.definition(id).is_some() {
                    matched_id = Some(id);
                }
            }
        }
        self.file_cache.store(name, language_id, matched_id);
        matched_id.and_then(|id| self.definition(id))
    }

    /// Icon definition for a folder, preferring expanded/folder-name specific
    /// entries and falling back to the generic folder icon.
    pub fn folder_definition(&self, name: &str, expanded: bool) -> Option<&IconDefinition> {
        if self.builtin_badges {
            return None;
        }
        let named = if expanded {
            self.folder_names_expanded.get(name)
        } else {
            self.folder_names.get(name)
        };
        if let Some(def) = named.and_then(|id| self.definition(id)) {
            return Some(def);
        }
        let fallback = if expanded {
            self.folder_expanded.as_deref().or(self.folder.as_deref())
        } else {
            self.folder.as_deref()
        };
        fallback.and_then(|id| self.definition(id))
    }
}

pub fn slugify(label: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "theme".to_string()
    } else {
        out
    }
}

// ===========================================================================
// Built-in color themes
// ===========================================================================

const BASE_DARK: &[(&str, &str)] = &[
    ("bg", "#1f1f1f"),
    ("bg-alt", "#181818"),
    ("titlebar-bg", "#181818"),
    ("activity-bg", "#181818"),
    ("sidebar-bg", "#181818"),
    ("statusbar-bg", "#181818"),
    ("tabbar-bg", "#181818"),
    ("tab-active-bg", "#1f1f1f"),
    ("panel-bg", "#1f1f1f"),
    ("panel-header-bg", "#181818"),
    ("border", "#2b2b2b"),
    ("fg", "#cccccc"),
    ("fg-dim", "#9d9d9d"),
    ("fg-title", "#e7e7e7"),
    ("fg-section", "#bbbbbb"),
    ("activity-fg", "#d7d7d7"),
    ("activity-fg-inactive", "#868686"),
    ("hover", "#2a2d2e"),
    ("selected", "#37373d"),
    ("input-bg", "#313131"),
    ("input-border", "#3c3c3c"),
    ("popup-bg", "#252526"),
    ("popup-border", "#454545"),
    ("active-bg", "#04395e"),
    ("active-fg", "#ffffff"),
    ("accent", "#0078d4"),
    ("accent-hover", "#026ec1"),
    ("tab-close-hover", "#4d4d4d"),
    ("close-hover", "#c42b1c"),
    ("placeholder", "#7a7a7a"),
    ("placeholder-dim", "#8b8b8b"),
    ("match", "#4fc1ff"),
    ("match-active", "#9cdcfe"),
    ("selection", "#264f78"),
    ("current-line", "#282828"),
    ("line-number", "#6e7681"),
    ("cursor", "#aeafad"),
    ("crumb-sep", "#6e6e6e"),
    ("find-match", "rgba(234, 92, 0, 0.33)"),
    ("find-current", "rgba(81, 92, 106, 0.85)"),
    ("find-current-border", "#c8c8c8"),
    ("bracket-match", "#888888"),
    ("bracket-pair-1", "#ffd700"),
    ("bracket-pair-2", "#da70d6"),
    ("bracket-pair-3", "#179fff"),
    ("bracket-pair-4", "#ff8c00"),
    ("bracket-pair-5", "#87cefa"),
    ("bracket-pair-6", "#adff2f"),
    ("indent-guide", "rgba(255, 255, 255, 0.09)"),
    ("indent-guide-active", "rgba(255, 255, 255, 0.36)"),
    ("ruler", "rgba(255, 255, 255, 0.12)"),
    ("whitespace", "#3b3b3b"),
    ("scrollbar", "rgba(121, 121, 121, 0.4)"),
    ("scrollbar-hover", "rgba(160, 160, 160, 0.6)"),
    ("shadow", "rgba(0, 0, 0, 0.5)"),
    ("error", "#f14c4c"),
    ("warning", "#cca700"),
    ("info", "#3794ff"),
    ("badge-fg", "#1f1f1f"),
    ("tk-comment", "#6a9955"),
    ("tk-keyword", "#569cd6"),
    ("tk-control", "#c586c0"),
    ("tk-type", "#4ec9b0"),
    ("tk-function", "#dcdcaa"),
    ("tk-macro", "#dcdcaa"),
    ("tk-string", "#ce9178"),
    ("tk-number", "#b5cea8"),
    ("tk-operator", "#d4d4d4"),
    ("tk-punctuation", "#d4d4d4"),
    ("tk-property", "#9cdcfe"),
    ("tk-tag", "#569cd6"),
    ("tk-attribute", "#9cdcfe"),
    ("tk-constant", "#4fc1ff"),
    ("tk-variable", "#9cdcfe"),
    ("tk-heading", "#569cd6"),
    ("tk-link", "#4fc1ff"),
    ("tk-emphasis", "#d4d4d4"),
    ("tk-plain", "#d4d4d4"),
];

const BASE_LIGHT: &[(&str, &str)] = &[
    ("bg", "#ffffff"),
    ("bg-alt", "#f3f3f3"),
    ("titlebar-bg", "#f3f3f3"),
    ("activity-bg", "#f3f3f3"),
    ("sidebar-bg", "#f3f3f3"),
    ("statusbar-bg", "#f3f3f3"),
    ("tabbar-bg", "#f3f3f3"),
    ("tab-active-bg", "#ffffff"),
    ("panel-bg", "#ffffff"),
    ("panel-header-bg", "#f3f3f3"),
    ("border", "#e5e5e5"),
    ("fg", "#3b3b3b"),
    ("fg-dim", "#6f6f6f"),
    ("fg-title", "#1d1d1d"),
    ("fg-section", "#424242"),
    ("activity-fg", "#1f1f1f"),
    ("activity-fg-inactive", "#616161"),
    ("hover", "#e8e8e8"),
    ("selected", "#dce8f5"),
    ("input-bg", "#ffffff"),
    ("input-border", "#cecece"),
    ("popup-bg", "#f8f8f8"),
    ("popup-border", "#c8c8c8"),
    ("active-bg", "#0060c0"),
    ("active-fg", "#ffffff"),
    ("accent", "#005fb8"),
    ("accent-hover", "#0258a8"),
    ("tab-close-hover", "#c8c8c8"),
    ("close-hover", "#e81123"),
    ("placeholder", "#767676"),
    ("placeholder-dim", "#8b8b8b"),
    ("match", "#0066bf"),
    ("match-active", "#0000ff"),
    ("selection", "#add6ff"),
    ("current-line", "#f2f2f2"),
    ("line-number", "#237893"),
    ("cursor", "#000000"),
    ("crumb-sep", "#9d9d9d"),
    ("find-match", "rgba(234, 92, 0, 0.25)"),
    ("find-current", "rgba(255, 150, 50, 0.5)"),
    ("find-current-border", "#f38518"),
    ("bracket-match", "#8a8a8a"),
    ("bracket-pair-1", "#0431fa"),
    ("bracket-pair-2", "#319331"),
    ("bracket-pair-3", "#7b3814"),
    ("bracket-pair-4", "#bf8803"),
    ("bracket-pair-5", "#8a2be2"),
    ("bracket-pair-6", "#008080"),
    ("indent-guide", "rgba(0, 0, 0, 0.09)"),
    ("indent-guide-active", "rgba(0, 0, 0, 0.36)"),
    ("ruler", "rgba(0, 0, 0, 0.12)"),
    ("whitespace", "#b3b3b3"),
    ("scrollbar", "rgba(100, 100, 100, 0.4)"),
    ("scrollbar-hover", "rgba(100, 100, 100, 0.7)"),
    ("shadow", "rgba(0, 0, 0, 0.2)"),
    ("error", "#e51400"),
    ("warning", "#bf8803"),
    ("info", "#1a85ff"),
    ("badge-fg", "#ffffff"),
    ("tk-comment", "#008000"),
    ("tk-keyword", "#0000ff"),
    ("tk-control", "#af00db"),
    ("tk-type", "#267f99"),
    ("tk-function", "#795e26"),
    ("tk-macro", "#795e26"),
    ("tk-string", "#a31515"),
    ("tk-number", "#098658"),
    ("tk-operator", "#000000"),
    ("tk-punctuation", "#000000"),
    ("tk-property", "#001080"),
    ("tk-tag", "#800000"),
    ("tk-attribute", "#0451a5"),
    ("tk-constant", "#0070c1"),
    ("tk-variable", "#001080"),
    ("tk-heading", "#800000"),
    ("tk-link", "#0070c1"),
    ("tk-emphasis", "#000000"),
    ("tk-plain", "#000000"),
];

const BASE_HC: &[(&str, &str)] = &[
    ("bg", "#000000"),
    ("bg-alt", "#000000"),
    ("titlebar-bg", "#000000"),
    ("activity-bg", "#000000"),
    ("sidebar-bg", "#000000"),
    ("statusbar-bg", "#000000"),
    ("tabbar-bg", "#000000"),
    ("tab-active-bg", "#000000"),
    ("panel-bg", "#000000"),
    ("panel-header-bg", "#000000"),
    ("border", "#6fc3df"),
    ("fg", "#ffffff"),
    ("fg-dim", "#d4d4d4"),
    ("fg-title", "#ffffff"),
    ("fg-section", "#ffffff"),
    ("activity-fg", "#ffffff"),
    ("activity-fg-inactive", "#ffffff"),
    ("hover", "#1f1f1f"),
    ("selected", "#0f4a85"),
    ("input-bg", "#000000"),
    ("input-border", "#6fc3df"),
    ("popup-bg", "#000000"),
    ("popup-border", "#6fc3df"),
    ("active-bg", "#0078d4"),
    ("active-fg", "#ffffff"),
    ("accent", "#f38518"),
    ("accent-hover", "#f8a24a"),
    ("selection", "#264f78"),
    ("current-line", "#0a0a0a"),
    ("line-number", "#ffffff"),
    ("cursor", "#ffffff"),
    ("crumb-sep", "#d4d4d4"),
    ("match", "#9cdcfe"),
    ("match-active", "#ffffff"),
    ("find-current-border", "#f38518"),
    ("bracket-match", "#ffffff"),
    ("bracket-pair-1", "#ffd700"),
    ("bracket-pair-2", "#da70d6"),
    ("bracket-pair-3", "#179fff"),
    ("bracket-pair-4", "#ff8c00"),
    ("bracket-pair-5", "#87cefa"),
    ("bracket-pair-6", "#adff2f"),
    ("indent-guide", "rgba(212, 212, 212, 0.3)"),
    ("indent-guide-active", "rgba(255, 255, 255, 0.8)"),
    ("ruler", "rgba(212, 212, 212, 0.4)"),
    ("whitespace", "#9d9d9d"),
    ("error", "#f48771"),
    ("warning", "#cca700"),
    ("info", "#3794ff"),
    ("badge-fg", "#000000"),
    ("tk-comment", "#7ca668"),
    ("tk-keyword", "#569cd6"),
    ("tk-control", "#d670d6"),
    ("tk-type", "#4ec9b0"),
    ("tk-function", "#dcdcaa"),
    ("tk-macro", "#dcdcaa"),
    ("tk-string", "#ce9178"),
    ("tk-number", "#b5cea8"),
    ("tk-operator", "#d4d4d4"),
    ("tk-punctuation", "#d4d4d4"),
    ("tk-property", "#9cdcfe"),
    ("tk-tag", "#569cd6"),
    ("tk-attribute", "#9cdcfe"),
    ("tk-constant", "#4fc1ff"),
    ("tk-variable", "#9cdcfe"),
    ("tk-heading", "#569cd6"),
    ("tk-link", "#4fc1ff"),
    ("tk-emphasis", "#ffffff"),
    ("tk-plain", "#ffffff"),
];

/// Base CSS variables matching `src/workbench/theme.css` for a theme class.
pub fn base_vars(kind: Theme) -> BTreeMap<String, String> {
    let base = match kind {
        Theme::Dark => BASE_DARK,
        Theme::Light => BASE_LIGHT,
        Theme::HighContrast => BASE_HC,
    };
    base.iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

fn theme_with_overrides(
    id: &str,
    label: &str,
    kind: Theme,
    overrides: &[(&str, &str)],
) -> ColorTheme {
    let mut vars = base_vars(kind);
    for (k, v) in overrides {
        vars.insert((*k).to_string(), (*v).to_string());
    }
    let explicit = |key: &str| overrides.iter().any(|(k, _)| *k == key);
    let bg = vars.get("bg").cloned().unwrap_or_else(|| "#1f1f1f".into());
    let alt = vars.get("bg-alt").cloned().unwrap_or_else(|| "#181818".into());
    for key in ["titlebar-bg", "activity-bg", "sidebar-bg", "statusbar-bg", "tabbar-bg"] {
        if !explicit(key) {
            vars.insert(key.to_string(), alt.clone());
        }
    }
    if !explicit("tab-active-bg") {
        vars.insert("tab-active-bg".to_string(), bg.clone());
    }
    if !explicit("panel-bg") {
        vars.insert("panel-bg".to_string(), bg);
    }
    if !explicit("panel-header-bg") {
        vars.insert("panel-header-bg".to_string(), alt);
    }
    ColorTheme::with_vars(id.to_string(), label.to_string(), kind, vars, None, true)
}

fn render_theme_css(vars: &BTreeMap<String, String>) -> Arc<str> {
    let mut css = String::with_capacity(vars.len() * 24);
    for (key, value) in vars {
        css.push_str("--");
        css.push_str(key);
        css.push_str(": ");
        css.push_str(value);
        css.push_str("; ");
    }
    Arc::from(css)
}

const MONOKAI: &[(&str, &str)] = &[
    ("bg", "#272822"),
    ("bg-alt", "#1e1f1c"),
    ("border", "#3b3d35"),
    ("fg", "#f8f8f2"),
    ("fg-dim", "#a6a69c"),
    ("fg-title", "#f8f8f2"),
    ("fg-section", "#f8f8f2"),
    ("hover", "#3e3d32"),
    ("selected", "#49483e"),
    ("input-bg", "#1e1f1c"),
    ("input-border", "#49483e"),
    ("popup-bg", "#1e1f1c"),
    ("popup-border", "#49483e"),
    ("active-bg", "#49483e"),
    ("accent", "#a6e22e"),
    ("accent-hover", "#8fc923"),
    ("selection", "#49483e"),
    ("current-line", "#32332c"),
    ("line-number", "#75715e"),
    ("cursor", "#f8f8f0"),
    ("match", "#e6db74"),
    ("tk-comment", "#75715e"),
    ("tk-keyword", "#f92672"),
    ("tk-control", "#f92672"),
    ("tk-type", "#66d9ef"),
    ("tk-function", "#a6e22e"),
    ("tk-macro", "#a6e22e"),
    ("tk-string", "#e6db74"),
    ("tk-number", "#ae81ff"),
    ("tk-operator", "#f92672"),
    ("tk-punctuation", "#f8f8f2"),
    ("tk-property", "#f8f8f2"),
    ("tk-tag", "#f92672"),
    ("tk-attribute", "#a6e22e"),
    ("tk-constant", "#ae81ff"),
    ("tk-variable", "#f8f8f2"),
    ("tk-heading", "#a6e22e"),
    ("tk-link", "#66d9ef"),
    ("tk-plain", "#f8f8f2"),
];

const DRACULA: &[(&str, &str)] = &[
    ("bg", "#282a36"),
    ("bg-alt", "#21222c"),
    ("border", "#44475a"),
    ("fg", "#f8f8f2"),
    ("fg-dim", "#6272a4"),
    ("fg-title", "#f8f8f2"),
    ("fg-section", "#f8f8f2"),
    ("hover", "#44475a"),
    ("selected", "#44475a"),
    ("input-bg", "#21222c"),
    ("input-border", "#44475a"),
    ("popup-bg", "#21222c"),
    ("popup-border", "#44475a"),
    ("active-bg", "#44475a"),
    ("accent", "#bd93f9"),
    ("accent-hover", "#a97ef0"),
    ("selection", "#44475a"),
    ("current-line", "#44475a"),
    ("line-number", "#6272a4"),
    ("cursor", "#f8f8f2"),
    ("match", "#50fa7b"),
    ("tk-comment", "#6272a4"),
    ("tk-keyword", "#ff79c6"),
    ("tk-control", "#ff79c6"),
    ("tk-type", "#8be9fd"),
    ("tk-function", "#50fa7b"),
    ("tk-macro", "#50fa7b"),
    ("tk-string", "#f1fa8c"),
    ("tk-number", "#bd93f9"),
    ("tk-operator", "#ff79c6"),
    ("tk-punctuation", "#f8f8f2"),
    ("tk-property", "#f8f8f2"),
    ("tk-tag", "#ff79c6"),
    ("tk-attribute", "#50fa7b"),
    ("tk-constant", "#bd93f9"),
    ("tk-variable", "#f8f8f2"),
    ("tk-heading", "#bd93f9"),
    ("tk-link", "#8be9fd"),
    ("tk-plain", "#f8f8f2"),
];

const NORD: &[(&str, &str)] = &[
    ("bg", "#2e3440"),
    ("bg-alt", "#272c36"),
    ("border", "#3b4252"),
    ("fg", "#d8dee9"),
    ("fg-dim", "#81a1c1"),
    ("fg-title", "#eceff4"),
    ("fg-section", "#e5e9f0"),
    ("hover", "#3b4252"),
    ("selected", "#434c5e"),
    ("input-bg", "#2e3440"),
    ("input-border", "#4c566a"),
    ("popup-bg", "#3b4252"),
    ("popup-border", "#4c566a"),
    ("active-bg", "#434c5e"),
    ("accent", "#88c0d0"),
    ("accent-hover", "#8fbcbb"),
    ("selection", "#434c5e"),
    ("current-line", "#3b4252"),
    ("line-number", "#4c566a"),
    ("cursor", "#d8dee9"),
    ("match", "#88c0d0"),
    ("tk-comment", "#616e88"),
    ("tk-keyword", "#81a1c1"),
    ("tk-control", "#81a1c1"),
    ("tk-type", "#8fbcbb"),
    ("tk-function", "#88c0d0"),
    ("tk-macro", "#88c0d0"),
    ("tk-string", "#a3be8c"),
    ("tk-number", "#b48ead"),
    ("tk-operator", "#81a1c1"),
    ("tk-punctuation", "#eceff4"),
    ("tk-property", "#d8dee9"),
    ("tk-tag", "#81a1c1"),
    ("tk-attribute", "#8fbcbb"),
    ("tk-constant", "#b48ead"),
    ("tk-variable", "#d8dee9"),
    ("tk-heading", "#88c0d0"),
    ("tk-link", "#8fbcbb"),
    ("tk-plain", "#d8dee9"),
];

const ONE_DARK: &[(&str, &str)] = &[
    ("bg", "#282c34"),
    ("bg-alt", "#21252b"),
    ("titlebar-bg", "#282c34"),
    ("activity-bg", "#282c34"),
    ("sidebar-bg", "#21252b"),
    ("statusbar-bg", "#21252b"),
    ("tabbar-bg", "#21252b"),
    ("tab-active-bg", "#282c34"),
    ("panel-bg", "#282c34"),
    ("panel-header-bg", "#282c34"),
    ("border", "#3e4451"),
    ("fg", "#abb2bf"),
    ("fg-dim", "#5c6370"),
    ("fg-title", "#e6e6e6"),
    ("fg-section", "#d7dae0"),
    ("hover", "#2c313a"),
    ("selected", "#3e4451"),
    ("input-bg", "#1d1f23"),
    ("input-border", "#3e4451"),
    ("popup-bg", "#21252b"),
    ("popup-border", "#3e4451"),
    ("active-bg", "#3e4451"),
    ("accent", "#61afef"),
    ("accent-hover", "#528bff"),
    ("selection", "#3e4451"),
    ("current-line", "#2c313c"),
    ("line-number", "#495162"),
    ("cursor", "#528bff"),
    ("match", "#e5c07b"),
    ("tk-comment", "#5c6370"),
    ("tk-keyword", "#c678dd"),
    ("tk-control", "#c678dd"),
    ("tk-type", "#e5c07b"),
    ("tk-function", "#61afef"),
    ("tk-macro", "#56b6c2"),
    ("tk-string", "#98c379"),
    ("tk-number", "#d19a66"),
    ("tk-operator", "#56b6c2"),
    ("tk-punctuation", "#abb2bf"),
    ("tk-property", "#e06c75"),
    ("tk-tag", "#e06c75"),
    ("tk-attribute", "#d19a66"),
    ("tk-constant", "#d19a66"),
    ("tk-variable", "#e06c75"),
    ("tk-heading", "#61afef"),
    ("tk-link", "#61afef"),
    ("tk-plain", "#abb2bf"),
];

const SOLARIZED_LIGHT: &[(&str, &str)] = &[
    ("bg", "#fdf6e3"),
    ("bg-alt", "#eee8d5"),
    ("border", "#d3cbb7"),
    ("fg", "#657b83"),
    ("fg-dim", "#93a1a1"),
    ("fg-title", "#073642"),
    ("fg-section", "#586e75"),
    ("hover", "#eee8d5"),
    ("selected", "#dfd8c4"),
    ("input-bg", "#fffbf0"),
    ("input-border", "#d3cbb7"),
    ("popup-bg", "#fdf6e3"),
    ("popup-border", "#d3cbb7"),
    ("active-bg", "#268bd2"),
    ("accent", "#268bd2"),
    ("accent-hover", "#1f6fa8"),
    ("selection", "#e4dcc6"),
    ("current-line", "#f4edda"),
    ("line-number", "#93a1a1"),
    ("cursor", "#586e75"),
    ("match", "#b58900"),
    ("badge-fg", "#fdf6e3"),
    ("tk-comment", "#93a1a1"),
    ("tk-keyword", "#859900"),
    ("tk-control", "#859900"),
    ("tk-type", "#b58900"),
    ("tk-function", "#268bd2"),
    ("tk-macro", "#cb4b16"),
    ("tk-string", "#2aa198"),
    ("tk-number", "#d33682"),
    ("tk-operator", "#859900"),
    ("tk-punctuation", "#657b83"),
    ("tk-property", "#268bd2"),
    ("tk-tag", "#268bd2"),
    ("tk-attribute", "#b58900"),
    ("tk-constant", "#d33682"),
    ("tk-variable", "#657b83"),
    ("tk-heading", "#268bd2"),
    ("tk-link", "#2aa198"),
    ("tk-plain", "#657b83"),
];

const GRUVBOX_DARK: &[(&str, &str)] = &[
    ("bg", "#282828"),
    ("bg-alt", "#1d2021"),
    ("border", "#3c3836"),
    ("fg", "#ebdbb2"),
    ("fg-dim", "#a89984"),
    ("fg-title", "#fbf1c7"),
    ("fg-section", "#d5c4a1"),
    ("hover", "#3c3836"),
    ("selected", "#504945"),
    ("input-bg", "#1d2021"),
    ("input-border", "#504945"),
    ("popup-bg", "#3c3836"),
    ("popup-border", "#504945"),
    ("active-bg", "#504945"),
    ("accent", "#fabd2f"),
    ("accent-hover", "#d79921"),
    ("selection", "#504945"),
    ("current-line", "#32302f"),
    ("line-number", "#7c6f64"),
    ("cursor", "#ebdbb2"),
    ("match", "#fabd2f"),
    ("tk-comment", "#928374"),
    ("tk-keyword", "#fb4934"),
    ("tk-control", "#fb4934"),
    ("tk-type", "#fabd2f"),
    ("tk-function", "#b8bb26"),
    ("tk-macro", "#fe8019"),
    ("tk-string", "#b8bb26"),
    ("tk-number", "#d3869b"),
    ("tk-operator", "#fe8019"),
    ("tk-punctuation", "#ebdbb2"),
    ("tk-property", "#83a598"),
    ("tk-tag", "#fb4934"),
    ("tk-attribute", "#fabd2f"),
    ("tk-constant", "#d3869b"),
    ("tk-variable", "#ebdbb2"),
    ("tk-heading", "#b8bb26"),
    ("tk-link", "#83a598"),
    ("tk-plain", "#ebdbb2"),
];

/// Metadata for built-in color themes, kept separate so name lookups (for
/// example while parsing settings) do not build the theme maps.
const BUILTIN_COLOR_THEME_META: &[(&str, &str, Theme)] = &[
    ("dark-modern", "Dark Modern", Theme::Dark),
    ("light-modern", "Light Modern", Theme::Light),
    ("high-contrast", "High Contrast", Theme::HighContrast),
    ("monokai", "Monokai", Theme::Dark),
    ("dracula", "Dracula", Theme::Dark),
    ("nord", "Nord", Theme::Dark),
    ("one-dark", "One Dark", Theme::Dark),
    ("gruvbox-dark", "Gruvbox Dark", Theme::Dark),
    ("solarized-light", "Solarized Light", Theme::Light),
];

/// VS Code default-theme aliases mapped to built-in theme ids.
fn color_theme_alias(name: &str) -> Option<&'static str> {
    const ALIASES: &[(&str, &str)] = &[
        ("dark+", "dark-modern"),
        ("default dark+", "dark-modern"),
        ("dark modern", "dark-modern"),
        ("light+", "light-modern"),
        ("default light+", "light-modern"),
        ("light modern", "light-modern"),
        ("hc", "high-contrast"),
        ("highcontrast", "high-contrast"),
        ("default high contrast", "high-contrast"),
        ("high contrast", "high-contrast"),
    ];
    ALIASES
        .iter()
        .find(|(alias, _)| name.eq_ignore_ascii_case(alias))
        .map(|(_, id)| *id)
}

static BUILTIN_COLOR_THEMES: LazyLock<Vec<ColorTheme>> = LazyLock::new(|| {
    vec![
        theme_with_overrides("dark-modern", Theme::Dark.name(), Theme::Dark, &[]),
        theme_with_overrides("light-modern", Theme::Light.name(), Theme::Light, &[]),
        theme_with_overrides("high-contrast", Theme::HighContrast.name(), Theme::HighContrast, &[]),
        theme_with_overrides("monokai", "Monokai", Theme::Dark, MONOKAI),
        theme_with_overrides("dracula", "Dracula", Theme::Dark, DRACULA),
        theme_with_overrides("nord", "Nord", Theme::Dark, NORD),
        theme_with_overrides("one-dark", "One Dark", Theme::Dark, ONE_DARK),
        theme_with_overrides("gruvbox-dark", "Gruvbox Dark", Theme::Dark, GRUVBOX_DARK),
        theme_with_overrides("solarized-light", "Solarized Light", Theme::Light, SOLARIZED_LIGHT),
    ]
});

/// Borrow the cached built-in color themes without rebuilding them.
pub fn builtin_color_themes_ref() -> &'static [ColorTheme] {
    &BUILTIN_COLOR_THEMES
}

/// Built-in color themes, with the original three first.
pub fn builtin_color_themes() -> Vec<ColorTheme> {
    builtin_color_themes_ref().to_vec()
}

/// Find a color theme by id or display label (case-insensitive), with a few
/// VS Code default-theme aliases.
pub fn find_color_theme<'a>(themes: &'a [ColorTheme], name: &str) -> Option<&'a ColorTheme> {
    find_color_theme_index(themes, name).map(|index| &themes[index])
}

/// Index of the color theme [`find_color_theme`] would select.
pub fn find_color_theme_index(themes: &[ColorTheme], name: &str) -> Option<usize> {
    let wanted = name.trim();
    if wanted.is_empty() {
        return None;
    }
    let alias = color_theme_alias(wanted);
    themes.iter().position(|theme| {
        theme.id.eq_ignore_ascii_case(wanted)
            || theme.label.eq_ignore_ascii_case(wanted)
            || alias.is_some_and(|a| theme.id == a)
    })
}

/// Theme class implied by a VS Code manifest `uiTheme` hint, if any.
pub(crate) fn theme_kind_for_ui_theme(ui_theme: Option<&str>) -> Option<Theme> {
    let lower = ui_theme?.to_ascii_lowercase();
    if lower == "vs" || lower == "vs-light" || lower == "hc-light" {
        Some(Theme::Light)
    } else if lower.starts_with("hc") {
        Some(Theme::HighContrast)
    } else if lower == "vs-dark" {
        Some(Theme::Dark)
    } else {
        None
    }
}

/// Base [`Theme`] class for a built-in color theme name (extension themes fall
/// back to `Theme::from_name`).
pub fn builtin_theme_kind(name: &str) -> Option<Theme> {
    let wanted = name.trim();
    if wanted.is_empty() {
        return None;
    }
    let alias = color_theme_alias(wanted);
    BUILTIN_COLOR_THEME_META.iter().find_map(|&(id, label, kind)| {
        (id.eq_ignore_ascii_case(wanted)
            || label.eq_ignore_ascii_case(wanted)
            || alias == Some(id))
        .then_some(kind)
    })
}

// ===========================================================================
// VS Code color-theme JSON parsing
// ===========================================================================

fn parse_color_hex(value: &str) -> Option<(u8, u8, u8)> {
    let hex = value.trim().trim_start_matches('#');
    let bytes = hex.as_bytes();
    if bytes.len() == 3 && bytes.iter().all(|b| b.is_ascii_hexdigit()) {
        let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
        let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
        let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
        return Some((r, g, b));
    }
    if bytes.len() >= 6 && bytes[..6].iter().all(|b| b.is_ascii_hexdigit()) {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        return Some((r, g, b));
    }
    None
}

fn luminance(value: &str) -> Option<f32> {
    let (r, g, b) = parse_color_hex(value)?;
    Some((0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b)) / 255.0)
}

fn vscode_color_var(key: &str) -> Option<&'static str> {
    Some(match key {
        "editor.background" => "bg",
        "panel.background" | "terminal.background" => "panel-bg",
        "sideBar.background" => "sidebar-bg",
        "activityBar.background" => "activity-bg",
        "titleBar.activeBackground" => "titlebar-bg",
        "statusBar.background" => "statusbar-bg",
        "tab.activeBackground" => "tab-active-bg",
        "tab.inactiveBackground" | "editorGroupHeader.tabsBackground" => "tabbar-bg",
        "editor.foreground" | "sideBar.foreground" | "foreground" => "fg",
        "activityBar.foreground" => "activity-fg",
        "activityBar.inactiveForeground" => "activity-fg-inactive",
        "descriptionForeground" | "editorLineNumber.foreground" => "line-number",
        "editorLineNumber.activeForeground" => "fg",
        "editorCursor.foreground" => "cursor",
        "editor.selectionBackground" | "editor.inactiveSelectionBackground" => "selection",
        "editor.lineHighlightBackground" => "current-line",
        "editor.findMatchBackground" | "editor.findMatchHighlightBackground" => "find-match",
        "editor.findMatchBorder" | "editor.findMatchHighlightBorder" => "find-current-border",
        "editorBracketMatch.border" => "bracket-match",
        "editorBracketHighlight.foreground1"
        | "editorBracketPairGuide.background1"
        | "editorBracketPairGuide.activeBackground1" => "bracket-pair-1",
        "editorBracketHighlight.foreground2"
        | "editorBracketPairGuide.background2"
        | "editorBracketPairGuide.activeBackground2" => "bracket-pair-2",
        "editorBracketHighlight.foreground3"
        | "editorBracketPairGuide.background3"
        | "editorBracketPairGuide.activeBackground3" => "bracket-pair-3",
        "editorBracketHighlight.foreground4"
        | "editorBracketPairGuide.background4"
        | "editorBracketPairGuide.activeBackground4" => "bracket-pair-4",
        "editorBracketHighlight.foreground5"
        | "editorBracketPairGuide.background5"
        | "editorBracketPairGuide.activeBackground5" => "bracket-pair-5",
        "editorBracketHighlight.foreground6"
        | "editorBracketPairGuide.background6"
        | "editorBracketPairGuide.activeBackground6" => "bracket-pair-6",
        "editorIndentGuide.background" | "editorIndentGuide.background1" => "indent-guide",
        "editorIndentGuide.activeBackground" | "editorIndentGuide.activeBackground1" => {
            "indent-guide-active"
        }
        "editorRuler.foreground" => "ruler",
        "editorWhitespace.foreground" => "whitespace",
        "focusBorder"
        | "sideBar.border"
        | "panel.border"
        | "editorGroup.border"
        | "tab.border"
        | "input.border"
        | "menu.border"
        | "quickInput.border"
        | "editorSuggestWidget.border" => "border",
        "button.background" | "activityBarBadge.background" | "badge.background" => "accent",
        "button.hoverBackground" => "accent-hover",
        "list.hoverBackground" => "hover",
        "list.activeSelectionBackground" | "list.inactiveSelectionBackground" => "selected",
        "list.activeSelectionForeground" => "active-fg",
        "input.background" => "input-bg",
        "menu.background" | "quickInput.background" | "editorSuggestWidget.background" => "popup-bg",
        "scrollbarSlider.background" => "scrollbar",
        "scrollbarSlider.hoverBackground" => "scrollbar-hover",
        "errorForeground" | "editorError.foreground" => "error",
        "editorWarning.foreground" => "warning",
        "editorInfo.foreground" => "info",
        "terminal.foreground" => "fg",
        _ => return None,
    })
}

fn token_vars_for_scope(scope: &str) -> Vec<&'static str> {
    let s = scope.trim();
    let lower = s.to_ascii_lowercase();
    if lower.is_empty() || lower == "source" || lower == "text" || lower == "text.plain" {
        return vec!["tk-plain"];
    }
    if lower.starts_with("comment") || lower.starts_with("punctuation.definition.comment") {
        return vec!["tk-comment"];
    }
    if lower.starts_with("keyword.control") {
        return vec!["tk-control"];
    }
    if lower.starts_with("keyword.operator") {
        return vec!["tk-operator"];
    }
    if lower.starts_with("keyword") || lower.starts_with("storage") {
        return vec!["tk-keyword"];
    }
    if lower.contains("macro") {
        return vec!["tk-macro"];
    }
    if lower.starts_with("entity.name.function")
        || lower.starts_with("support.function")
        || lower.starts_with("variable.function")
    {
        return vec!["tk-function"];
    }
    if lower.starts_with("entity.name.type")
        || lower.starts_with("entity.name.class")
        || lower.starts_with("entity.name.struct")
        || lower.starts_with("entity.name.enum")
        || lower.starts_with("entity.name.interface")
        || lower.starts_with("entity.other.inherited-class")
        || lower.starts_with("support.type")
        || lower.starts_with("support.class")
    {
        return vec!["tk-type"];
    }
    if lower.starts_with("string") || lower.starts_with("punctuation.definition.string") {
        return vec!["tk-string"];
    }
    if lower.starts_with("constant.numeric") {
        return vec!["tk-number"];
    }
    if lower.starts_with("constant") || lower.starts_with("support.constant") {
        return vec!["tk-constant"];
    }
    if lower.starts_with("entity.name.tag") || lower.starts_with("punctuation.definition.tag") {
        return vec!["tk-tag"];
    }
    if lower.starts_with("entity.other.attribute-name") {
        return vec!["tk-attribute"];
    }
    if lower.starts_with("variable.other.property")
        || lower.starts_with("variable.other.member")
        || lower.contains("mapping.key")
        || lower.ends_with("object-literal.key")
    {
        return vec!["tk-property"];
    }
    if lower.starts_with("variable") || lower.starts_with("meta.definition.variable") {
        return vec!["tk-variable"];
    }
    if lower.starts_with("markup.heading") {
        return vec!["tk-heading"];
    }
    if lower.starts_with("markup.underline.link") || lower.starts_with("string.other.link") {
        return vec!["tk-link"];
    }
    if lower.starts_with("markup.italic")
        || lower.starts_with("markup.bold")
        || lower.starts_with("markup.raw")
        || lower.starts_with("markup.quote")
    {
        return vec!["tk-emphasis"];
    }
    if lower.starts_with("punctuation") {
        return vec!["tk-punctuation"];
    }
    Vec::new()
}

fn apply_token_entries(vars: &mut BTreeMap<String, String>, entries: &Value) {
    let Some(list) = entries.as_array() else {
        return;
    };
    for entry in list {
        let Some(settings) = entry.get("settings") else {
            continue;
        };
        let Some(fg) = settings
            .get("foreground")
            .and_then(Value::as_str)
            .and_then(sanitize_css_color)
        else {
            continue;
        };
        let Some(scopes) = entry.get("scope") else {
            continue;
        };
        let mut apply_scope = |scope: &str| {
            for var in token_vars_for_scope(scope) {
                vars.insert(var.to_string(), fg.clone());
            }
        };
        match scopes {
            Value::String(s) => {
                for part in s.split(',') {
                    apply_scope(part);
                }
            }
            Value::Array(items) => {
                for item in items {
                    if let Some(s) = item.as_str() {
                        for part in s.split(',') {
                            apply_scope(part);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

const MAX_THEME_FILE_BYTES: u64 = 4 * 1024 * 1024;

fn absolute_normalized(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Some(normalized)
}

/// Resolve `path` inside `root`, rejecting lexical traversal and symlinks that
/// escape the extension directory. Missing paths are still rejected when they
/// lexically escape; existing paths are returned canonicalized.
fn resolve_within_root(path: &Path, root: &Path) -> Option<PathBuf> {
    let root_abs = absolute_normalized(root)?;
    let root_canon = std::fs::canonicalize(&root_abs).ok()?;
    let candidate = if path.is_absolute() {
        absolute_normalized(path)?
    } else {
        absolute_normalized(&root_abs.join(path))?
    };
    if !candidate.starts_with(&root_abs) && !candidate.starts_with(&root_canon) {
        return None;
    }
    if candidate.exists() {
        let canonical = std::fs::canonicalize(&candidate).ok()?;
        if !canonical.starts_with(&root_canon) {
            return None;
        }
        return Some(canonical);
    }
    Some(candidate)
}

/// Validate that an extension theme contribution path stays inside the
/// extension's root directory, returning the resolved path when safe.
pub(crate) fn resolve_theme_contribution_path(path: &Path, root: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() || root.as_os_str().is_empty() {
        return None;
    }
    resolve_within_root(path, root)
}

fn read_theme_text(path: &Path, root: Option<&Path>) -> Result<(PathBuf, String), String> {
    let resolved = match root {
        Some(root) => resolve_within_root(path, root)
            .ok_or_else(|| format!("theme path outside extension root: {}", path.display()))?,
        None => path.to_path_buf(),
    };
    let metadata = std::fs::metadata(&resolved)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("read {}: not a regular file", path.display()));
    }
    let file = std::fs::File::open(&resolved)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("read {}: not a regular file", path.display()));
    }
    if metadata.len() > MAX_THEME_FILE_BYTES {
        return Err(format!(
            "read {}: file exceeds {MAX_THEME_FILE_BYTES} byte limit",
            path.display()
        ));
    }
    let mut text = String::new();
    file.take(MAX_THEME_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if text.len() as u64 > MAX_THEME_FILE_BYTES {
        return Err(format!(
            "read {}: file exceeds {MAX_THEME_FILE_BYTES} byte limit",
            path.display()
        ));
    }
    Ok((resolved, text))
}

fn load_theme_value(
    path: &Path,
    root: Option<&Path>,
    depth: u8,
) -> Result<(PathBuf, Value), String> {
    if depth > 4 {
        return Err("theme include nesting too deep".into());
    }
    let (resolved_path, text) = read_theme_text(path, root)?;
    let mut value = super::settings::parse_jsonc(&text)
        .map_err(|e| format!("{}: {e}", resolved_path.display()))?;
    let dir = resolved_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    // Resolve relative string tokenColors paths against the file that declared
    // them, before merging an included base theme into its child.
    absolutize_token_colors_path(&mut value, dir);
    let include = value
        .get("include")
        .and_then(Value::as_str)
        .map(str::to_string);
    let Some(include) = include else {
        return Ok((resolved_path, value));
    };
    let include_path = Path::new(&include);
    let base_path = if include_path.is_absolute() {
        include_path.to_path_buf()
    } else {
        dir.join(include_path)
    };
    let (_, mut base) = load_theme_value(&base_path, root, depth + 1)?;
    merge_theme_values(&mut base, &value);
    Ok((resolved_path, base))
}

fn absolutize_token_colors_path(value: &mut Value, dir: &Path) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let Some(Value::String(rel)) = obj.get_mut("tokenColors") else {
        return;
    };
    let path = Path::new(rel.as_str());
    if !path.is_absolute() {
        *rel = dir.join(path).to_string_lossy().into_owned();
    }
}

fn merge_theme_values(base: &mut Value, overlay: &Value) {
    match (base, overlay) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                match (k.as_str(), a.get_mut(k)) {
                    ("tokenColors", Some(Value::Array(existing))) => {
                        if let Some(items) = v.as_array() {
                            existing.extend(items.iter().cloned());
                        }
                    }
                    (_, Some(slot @ Value::Object(_))) if v.is_object() => {
                        merge_theme_values(slot, v);
                    }
                    _ => {
                        a.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (slot, overlay) => *slot = overlay.clone(),
    }
}

/// Parse a VS Code color theme JSON value. `base_dir` is used to resolve
/// `tokenColors`/`include` relative paths.
pub fn parse_color_theme_json(
    value: &Value,
    base_dir: &Path,
    id: &str,
    fallback_label: &str,
    path: Option<PathBuf>,
) -> Result<ColorTheme, String> {
    parse_color_theme_json_with_root(value, base_dir, None, id, fallback_label, path)
}

fn parse_color_theme_json_with_root(
    value: &Value,
    base_dir: &Path,
    root: Option<&Path>,
    id: &str,
    fallback_label: &str,
    path: Option<PathBuf>,
) -> Result<ColorTheme, String> {
    let label = value
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback_label)
        .to_string();
    let type_name = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("dark")
        .to_ascii_lowercase();
    let mut kind = match type_name.as_str() {
        "light" | "vs" | "vs-light" => Theme::Light,
        "hc" | "high contrast" | "hc-black" | "hc-light" => Theme::HighContrast,
        _ => Theme::Dark,
    };
    // Some themes omit `type`: infer from the editor background luminance.
    if value.get("type").is_none() {
        if let Some(bg) = value
            .get("colors")
            .and_then(|c| c.get("editor.background"))
            .and_then(Value::as_str)
        {
            if luminance(bg).is_some_and(|l| l > 0.55) {
                kind = Theme::Light;
            }
        }
    }
    let mut vars = base_vars(kind);
    let mut seen = std::collections::BTreeSet::new();
    if let Some(colors) = value.get("colors").and_then(Value::as_object) {
        for (key, raw) in colors {
            let Some(color) = raw.as_str().and_then(sanitize_css_color) else {
                continue;
            };
            seen.insert(key.as_str());
            if let Some(var) = vscode_color_var(key) {
                vars.insert(var.to_string(), color.clone());
            }
            if key == "sideBar.background" {
                vars.insert("sidebar-bg".to_string(), color.clone());
                vars.insert("bg-alt".to_string(), color.clone());
            }
            if key == "activityBar.background" {
                vars.insert("activity-bg".to_string(), color.clone());
            }
            if key == "editor.foreground" {
                vars.insert("tk-plain".to_string(), color.clone());
            }
            if key == "button.background" {
                vars.insert("accent".to_string(), color.clone());
            }
            if key == "editor.background" && !colors.contains_key("panel.background") {
                vars.insert("panel-bg".to_string(), color.clone());
            }
        }
        let editor_bg = vars.get("bg").cloned().unwrap_or_else(|| "#1f1f1f".into());
        let side_bg = vars.get("sidebar-bg").cloned().unwrap_or_else(|| editor_bg.clone());
        if !seen.contains("titleBar.activeBackground") {
            vars.insert("titlebar-bg".to_string(), side_bg.clone());
        }
        if !seen.contains("activityBar.background") {
            vars.insert("activity-bg".to_string(), side_bg.clone());
        }
        if !seen.contains("statusBar.background") {
            vars.insert("statusbar-bg".to_string(), side_bg.clone());
        }
        if !seen.contains("tab.inactiveBackground") && !seen.contains("editorGroupHeader.tabsBackground") {
            vars.insert("tabbar-bg".to_string(), side_bg);
        }
        if !seen.contains("tab.activeBackground") {
            vars.insert("tab-active-bg".to_string(), editor_bg);
        }
    }
    // Color theme tokenColors may be an inline array or a path to a JSON file.
    match value.get("tokenColors") {
        Some(Value::Array(_)) => {
            if let Some(entries) = value.get("tokenColors") {
                apply_token_entries(&mut vars, entries);
            }
        }
        Some(Value::String(rel)) => {
            let token_path = base_dir.join(rel);
            match read_theme_text(&token_path, root)
                .ok()
                .and_then(|(_, text)| super::settings::parse_jsonc(&text).ok())
            {
                Some(entries) => apply_token_entries(&mut vars, &entries),
                None => return Err(format!("cannot read tokenColors {}", token_path.display())),
            }
        }
        _ => {}
    }
    Ok(ColorTheme::with_vars(
        id.to_string(),
        label,
        kind,
        vars,
        path,
        false,
    ))
}

/// Load a color theme from a JSON file path.
pub fn load_color_theme_file(path: &Path, id: &str, fallback_label: &str) -> Result<ColorTheme, String> {
    let (resolved_path, value) = load_theme_value(path, None, 0)?;
    let base_dir = resolved_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    parse_color_theme_json_with_root(
        &value,
        base_dir,
        None,
        id,
        fallback_label,
        Some(path.to_path_buf()),
    )
}

/// Load a color theme contributed by an extension, keeping `include`,
/// `tokenColors` and all reads inside `root`.
pub(crate) fn load_color_theme_file_in_root(
    path: &Path,
    root: &Path,
    id: &str,
    fallback_label: &str,
) -> Result<ColorTheme, String> {
    let (resolved_path, value) = load_theme_value(path, Some(root), 0)?;
    let base_dir = resolved_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    parse_color_theme_json_with_root(
        &value,
        base_dir,
        Some(root),
        id,
        fallback_label,
        Some(path.to_path_buf()),
    )
}

// ===========================================================================
// Icon themes
// ===========================================================================

fn parse_icon_definitions(
    value: &Value,
    base_dir: &Path,
    root: Option<&Path>,
) -> BTreeMap<String, IconDefinition> {
    let mut out = BTreeMap::new();
    let Some(defs) = value.get("iconDefinitions").and_then(Value::as_object) else {
        return out;
    };
    // Icon themes with a top-level `fonts` table (e.g. Seti) refer to the
    // declared font implicitly; only bundled families are renderable.
    let default_font_family = value
        .get("fonts")
        .and_then(Value::as_array)
        .and_then(|fonts| {
            fonts
                .iter()
                .filter_map(|font| font.get("id").and_then(Value::as_str))
                .find(|id| bundled_font_family(id))
                .map(str::to_string)
        });
    for (id, raw) in defs {
        let Some(obj) = raw.as_object() else {
            continue;
        };
        let resolve_icon_path = |key: &str| {
            obj.get(key).and_then(Value::as_str).and_then(|p| {
                if p.trim().is_empty() {
                    return None;
                }
                let path = Path::new(p);
                let resolved = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    base_dir.join(path)
                };
                let resolved = match root {
                    Some(root) => resolve_within_root(&resolved, root)?,
                    None => resolved,
                };
                if resolved.exists() && !resolved.is_file() {
                    return None;
                }
                Some(resolved)
            })
        };
        let icon_path = resolve_icon_path("iconPath");
        let icon_mask_path = resolve_icon_path("iconMaskPath");
        let font_character = obj
            .get("fontCharacter")
            .and_then(Value::as_str)
            .map(decode_font_character);
        let font_color = obj.get("fontColor").and_then(Value::as_str).map(str::to_string);
        let font_size = obj.get("fontSize").and_then(Value::as_str).map(str::to_string);
        let font_family = obj
            .get("fontFamily")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| default_font_family.clone());
        out.insert(
            id.clone(),
            build_icon_definition(
                icon_path,
                icon_mask_path,
                font_character,
                font_color,
                font_size,
                font_family,
            ),
        );
    }
    out
}

/// VS Code stores `fontCharacter` as a literal character or as a `\uXXXX`
/// style escape (`"\\E001"` means U+E001).
fn decode_font_character(raw: &str) -> String {
    let s = raw.trim();
    let Some(hex) = s.strip_prefix('\\') else {
        return s.to_string();
    };
    if (hex.len() == 4 || hex.len() == 6) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        if let Ok(code) = u32::from_str_radix(hex, 16) {
            if let Some(ch) = char::from_u32(code) {
                return ch.to_string();
            }
        }
    }
    s.to_string()
}

fn string_map(value: &Value, key: &str, lowercase_keys: bool) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(obj) = value.get(key).and_then(Value::as_object) else {
        return out;
    };
    for (k, v) in obj {
        let Some(id) = v.as_str() else {
            continue;
        };
        let key = if lowercase_keys {
            k.trim_start_matches('.').to_ascii_lowercase()
        } else {
            k.clone()
        };
        out.insert(key, id.to_string());
    }
    out
}

/// Parse a VS Code icon theme JSON value.
pub fn parse_icon_theme_json(
    value: &Value,
    base_dir: &Path,
    id: &str,
    fallback_label: &str,
) -> Result<IconTheme, String> {
    parse_icon_theme_json_with_root(value, base_dir, None, id, fallback_label)
}

fn parse_icon_theme_json_with_root(
    value: &Value,
    base_dir: &Path,
    root: Option<&Path>,
    id: &str,
    fallback_label: &str,
) -> Result<IconTheme, String> {
    let label = value
        .get("label")
        .or_else(|| value.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback_label)
        .to_string();
    Ok(IconTheme {
        id: id.to_string(),
        label,
        is_builtin: false,
        builtin_badges: false,
        uses_current_color: value
            .get("usesCurrentColor")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        definitions: parse_icon_definitions(value, base_dir, root),
        file: value.get("file").and_then(Value::as_str).map(str::to_string),
        folder: value.get("folder").and_then(Value::as_str).map(str::to_string),
        folder_expanded: value
            .get("folderExpanded")
            .and_then(Value::as_str)
            .map(str::to_string),
        file_extensions: string_map(value, "fileExtensions", true),
        file_names: string_map(value, "fileNames", false),
        language_ids: string_map(value, "languageIds", false),
        folder_names: string_map(value, "folderNames", false),
        folder_names_expanded: string_map(value, "folderNamesExpanded", false),
        file_cache: FileLookupCache::default(),
        lazy: None,
    })
}

/// Load an icon theme JSON file from disk.
pub fn load_icon_theme_file(path: &Path, id: &str, fallback_label: &str) -> Result<IconTheme, String> {
    let (resolved_path, text) = read_theme_text(path, None)?;
    let value = super::settings::parse_jsonc(&text)
        .map_err(|e| format!("{}: {e}", resolved_path.display()))?;
    let base_dir = resolved_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    parse_icon_theme_json_with_root(&value, base_dir, None, id, fallback_label)
}

/// Load an icon theme contributed by an extension, keeping icon paths inside
/// `root`.
pub(crate) fn load_icon_theme_file_in_root(
    path: &Path,
    root: &Path,
    id: &str,
    fallback_label: &str,
) -> Result<IconTheme, String> {
    let (resolved_path, text) = read_theme_text(path, Some(root))?;
    let value = super::settings::parse_jsonc(&text)
        .map_err(|e| format!("{}: {e}", resolved_path.display()))?;
    let base_dir = resolved_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    parse_icon_theme_json_with_root(&value, base_dir, Some(root), id, fallback_label)
}

fn glyph_icon_theme(
    id: &str,
    label: &str,
    glyphs: &[(&str, &str, &str, &str)],
) -> IconTheme {
    let mut defs = BTreeMap::new();
    let mut file_extensions = BTreeMap::new();
    let mut file_names = BTreeMap::new();
    let mut language_ids = BTreeMap::new();
    for (def_id, extensions, names, language) in glyphs {
        let glyph = def_id
            .split_once(':')
            .map(|(g, _)| g)
            .unwrap_or(def_id);
        let color = def_id
            .split_once(':')
            .map(|(_, c)| c)
            .unwrap_or("#cccccc");
        defs.insert(
            def_id.to_string(),
            build_icon_definition(
                None,
                None,
                Some(glyph.to_string()),
                Some(color.to_string()),
                Some("11px".to_string()),
                None,
            ),
        );
        for ext in extensions.split_whitespace() {
            file_extensions.insert(ext.to_ascii_lowercase(), def_id.to_string());
        }
        for name in names.split_whitespace() {
            file_names.insert(name.to_string(), def_id.to_string());
        }
        if !language.is_empty() {
            language_ids.insert(language.to_string(), def_id.to_string());
        }
    }
    IconTheme {
        id: id.to_string(),
        label: label.to_string(),
        is_builtin: true,
        builtin_badges: false,
        uses_current_color: false,
        definitions: defs,
        file: None,
        folder: None,
        folder_expanded: None,
        file_extensions,
        file_names,
        language_ids,
        folder_names: BTreeMap::new(),
        folder_names_expanded: BTreeMap::new(),
        file_cache: FileLookupCache::default(),
        lazy: None,
    }
}

static BUILTIN_ICON_THEMES: LazyLock<Vec<IconTheme>> = LazyLock::new(|| {
    let seti_value: Value =
        serde_json::from_str(include_str!("../../assets/icons/seti-icon-theme.json"))
            .expect("bundled Seti icon theme JSON");
    let mut classic = parse_icon_theme_json(
        &seti_value,
        Path::new("assets/icons"),
        "bucode-classic",
        "Bucode Classic",
    )
    .expect("parse bundled Seti icon theme");
    classic.label = "Bucode Classic".to_string();
    classic.is_builtin = true;
    classic.builtin_badges = true;
    let glyphs = &[
        ("R:#dea584", "rs", "", "rust"),
        ("P:#4b8bbe", "py pyw", "", "python"),
        ("J:#f0db4f", "js mjs cjs jsx", "package-lock.json", "javascript"),
        ("T:#3178c6", "ts tsx", "tsconfig.json", "typescript"),
        ("{}:#cbcb41", "json jsonc", "", "json"),
        ("M:#519aba", "md markdown mdx", "README.md", "markdown"),
        ("G:#00add8", "go", "go.mod go.sum", "go"),
        ("C:#599eff", "c h", "", "c"),
        ("#:#f34b7d", "cpp cc cxx hpp hh", "", "cpp"),
        ("<>:#e34c26", "html htm", "", "html"),
        ("~:#563d7c", "css scss sass less", "", "css"),
        ("$:#4d5a5e", "sh bash zsh fish", ".bashrc .zshrc", "shellscript"),
        ("T:#9b9b9b", "toml", "Cargo.toml", "toml"),
        ("Y:#cb171e", "yaml yml", "", "yaml"),
        ("J:#cc3e44", "java", "", "java"),
        ("§:#68217a", "cs", "", "csharp"),
        ("S:#f05138", "swift", "", "swift"),
        ("R:#cc342d", "rb", "Gemfile", "ruby"),
        ("L:#000080", "lua", "", "lua"),
        ("Q:#e38c00", "sql", "", "sql"),
        ("X:#8a918c", "xml svg", "", "xml"),
        ("◆:#6f6f6f", "txt lock log", ".gitignore .editorconfig", "plaintext"),
    ];
    let pastel = &[
        ("R:#ffb4a2", "rs", "", "rust"),
        ("P:#ffd6a5", "py pyw", "", "python"),
        ("J:#fdffb6", "js mjs cjs jsx", "package-lock.json", "javascript"),
        ("T:#a0c4ff", "ts tsx", "tsconfig.json", "typescript"),
        ("{}:#bdb2ff", "json jsonc", "", "json"),
        ("M:#b8f2e6", "md markdown mdx", "README.md", "markdown"),
        ("G:#9bf6ff", "go", "go.mod go.sum", "go"),
        ("C:#caffbf", "c h", "", "c"),
        ("#:#ffadad", "cpp cc cxx hpp hh", "", "cpp"),
        ("<>:#ffc6ff", "html htm", "", "html"),
        ("~:#bdb2ff", "css scss sass less", "", "css"),
        ("$:#b8f2e6", "sh bash zsh fish", ".bashrc .zshrc", "shellscript"),
        ("T:#ffd6a5", "toml", "Cargo.toml", "toml"),
        ("Y:#ffadad", "yaml yml", "", "yaml"),
        ("J:#ffc6ff", "java", "", "java"),
        ("§:#caffbf", "cs", "", "csharp"),
        ("S:#ffb4a2", "swift", "", "swift"),
        ("R:#ffadad", "rb", "Gemfile", "ruby"),
        ("L:#a0c4ff", "lua", "", "lua"),
        ("Q:#fdffb6", "sql", "", "sql"),
        ("X:#bdb2ff", "xml svg", "", "xml"),
        ("◆:#9a9a9a", "txt lock log", ".gitignore .editorconfig", "plaintext"),
    ];
    vec![
        classic,
        glyph_icon_theme("bucode-glyphs", "Bucode Glyphs", glyphs),
        glyph_icon_theme("bucode-pastel", "Bucode Pastel", pastel),
    ]
});

/// Borrow the cached built-in icon themes without rebuilding them.
pub fn builtin_icon_themes_ref() -> &'static [IconTheme] {
    &BUILTIN_ICON_THEMES
}

/// Built-in file icon themes.
pub fn builtin_icon_themes() -> Vec<IconTheme> {
    builtin_icon_themes_ref().to_vec()
}

/// Find an icon theme by id or label (case-insensitive).
pub fn find_icon_theme<'a>(themes: &'a [IconTheme], name: &str) -> Option<&'a IconTheme> {
    find_icon_theme_index(themes, name).map(|index| &themes[index])
}

/// Index of the icon theme [`find_icon_theme`] would select.
pub fn find_icon_theme_index(themes: &[IconTheme], name: &str) -> Option<usize> {
    let wanted = name.trim();
    if wanted.is_empty() {
        return None;
    }
    themes.iter().position(|t| {
        t.id.eq_ignore_ascii_case(wanted) || t.label.eq_ignore_ascii_case(wanted)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_themes_are_complete_and_selectable() {
        let themes = builtin_color_themes();
        assert!(themes.len() >= 6);
        assert_eq!(find_color_theme(&themes, "Light Modern").unwrap().kind, Theme::Light);
        assert_eq!(find_color_theme(&themes, "high contrast").unwrap().kind, Theme::HighContrast);
        let monokai = find_color_theme(&themes, "Monokai").unwrap();
        assert_eq!(monokai.kind, Theme::Dark);
        assert_eq!(monokai.vars.get("tk-keyword").map(String::as_str), Some("#f92672"));
        assert_eq!(monokai.vars.get("bg").map(String::as_str), Some("#272822"));
        assert!(monokai.css().contains("--tk-keyword: #f92672;"));
        // Every theme defines all base variables of its class.
        for theme in &themes {
            for key in base_vars(theme.kind).keys() {
                assert!(theme.vars.contains_key(key), "{} missing {key}", theme.label);
            }
        }
        assert_eq!(builtin_theme_kind("Solarized Light"), Some(Theme::Light));
        assert_eq!(builtin_theme_kind("Dracula"), Some(Theme::Dark));
    }

    #[test]
    fn parses_extension_color_theme_json() {
        let value = serde_json::json!({
            "name": "Test Theme",
            "type": "dark",
            "colors": {
                "editor.background": "#101010",
                "editor.foreground": "#eeeeee",
                "editorLineNumber.foreground": "#555555",
                "focusBorder": "#ff00ff",
                "button.background": "#00aa88"
            },
            "tokenColors": [
                { "scope": "comment", "settings": { "foreground": "#008800" } },
                { "scope": ["keyword", "storage"], "settings": { "foreground": "#ff5555" } },
                { "scope": "string", "settings": { "foreground": "#ffee88" } },
                { "scope": "entity.name.function", "settings": { "foreground": "#66ccff" } }
            ]
        });
        let theme = parse_color_theme_json(&value, Path::new("/tmp"), "ext.theme", "Fallback", None).unwrap();
        assert_eq!(theme.label, "Test Theme");
        assert_eq!(theme.kind, Theme::Dark);
        assert_eq!(theme.vars["bg"], "#101010");
        assert_eq!(theme.vars["fg"], "#eeeeee");
        assert_eq!(theme.vars["tk-plain"], "#eeeeee");
        assert_eq!(theme.vars["line-number"], "#555555");
        assert_eq!(theme.vars["accent"], "#00aa88");
        assert_eq!(theme.vars["border"], "#ff00ff");
        assert_eq!(theme.vars["tk-comment"], "#008800");
        assert_eq!(theme.vars["tk-keyword"], "#ff5555");
        assert_eq!(theme.vars["tk-string"], "#ffee88");
        assert_eq!(theme.vars["tk-function"], "#66ccff");
        assert!(!theme.is_builtin);
    }

    #[test]
    fn extension_color_theme_rejects_css_injection_values() {
        let value = serde_json::json!({
            "name": "Injected",
            "colors": {
                "editor.background":
                    "#101010; } body { background: url(https://evil.example/x) }",
                "editor.foreground": "rgb(1, 2, 3)",
                "sideBar.background": "red"
            },
            "tokenColors": [
                {
                    "scope": "comment",
                    "settings": { "foreground": "#008800; background: url(x)" }
                },
                {
                    "scope": "keyword",
                    "settings": { "foreground": "hsl(120 50% 50%)" }
                }
            ]
        });
        let theme = parse_color_theme_json(
            &value,
            Path::new("/tmp"),
            "ext.injected",
            "Injected",
            None,
        )
        .unwrap();
        assert_eq!(theme.vars["bg"], "#1f1f1f");
        assert_eq!(theme.vars["fg"], "rgb(1, 2, 3)");
        assert_eq!(theme.vars["sidebar-bg"], "red");
        assert_eq!(theme.vars["tk-comment"], "#6a9955");
        assert_eq!(theme.vars["tk-keyword"], "hsl(120 50% 50%)");
        assert!(!theme.css().contains("url("));
        assert!(!theme.css().contains('}'));
    }

    #[test]
    fn parses_icon_theme_json_and_resolves_associations() {
        let dir = std::env::temp_dir().join(format!("bucode-icon-theme-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("rust.svg"), "<svg/>").unwrap();
        let value = serde_json::json!({
            "iconDefinitions": {
                "rust": { "iconPath": "./rust.svg" },
                "ts": { "fontCharacter": "T", "fontColor": "#3178c6" },
                "cargo": { "fontCharacter": "\\E001", "fontColor": "#dea584" },
                "folder": { "iconPath": "/abs/folder.svg" }
            },
            "file": "rust",
            "folder": "folder",
            "fileExtensions": { "rs": "rust", "d.ts": "ts", "ts": "ts" },
            "fileNames": { "Cargo.toml": "cargo" },
            "languageIds": { "rust": "rust" }
        });
        let theme = parse_icon_theme_json(&value, &dir, "ext.icons", "Fallback").unwrap();
        assert_eq!(theme.label, "Fallback");
        let rust = theme.file_definition("main.rs", None).unwrap();
        assert_eq!(rust.icon_path.as_deref(), Some(dir.join("rust.svg").as_path()));
        assert_eq!(
            rust.icon_path_css.as_deref(),
            Some(dir.join("./rust.svg").to_string_lossy().as_ref())
        );
        assert!(rust.glyph_style.is_none());
        let main_ts = theme.file_definition("main.ts", Some("typescript")).unwrap();
        assert_eq!(main_ts.font_character.as_deref(), Some("T"));
        assert_eq!(main_ts.glyph_style.as_deref(), Some("color: #3178c6;"));
        assert_eq!(theme.file_definition("types.d.ts", None).unwrap().font_character.as_deref(), Some("T"));
        let cargo = theme.file_definition("Cargo.toml", Some("toml")).unwrap();
        assert_eq!(cargo.font_character.as_deref(), Some("\u{E001}"));
        // Private-use glyphs need an unloaded icon font and render no CSS.
        assert!(cargo.glyph_style.is_none());
        assert_eq!(theme.file_definition("unknown.xyz", Some("rust")).unwrap().icon_path.as_deref(), Some(dir.join("rust.svg").as_path()));
        assert_eq!(theme.folder_definition("src", false).unwrap().icon_path.as_deref(), Some(Path::new("/abs/folder.svg")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_theme_metadata_matches_cached_themes_and_aliases() {
        let themes = builtin_color_themes_ref();
        assert_eq!(BUILTIN_COLOR_THEME_META.len(), themes.len());
        for (index, &(id, label, kind)) in BUILTIN_COLOR_THEME_META.iter().enumerate() {
            assert_eq!(themes[index].id, id);
            assert_eq!(themes[index].label, label);
            assert_eq!(themes[index].kind, kind);
            assert_eq!(builtin_theme_kind(id), Some(kind));
            assert_eq!(builtin_theme_kind(label), Some(kind));
            assert_eq!(find_color_theme_index(themes, id), Some(index));
        }
        assert!(std::ptr::eq(
            builtin_color_themes_ref().as_ptr(),
            builtin_color_themes_ref().as_ptr()
        ));
        let cloned = builtin_color_themes();
        assert!(Arc::ptr_eq(&themes[0].css_cache, &cloned[0].css_cache));
        assert_eq!(builtin_theme_kind("dark+"), Some(Theme::Dark));
        assert_eq!(builtin_theme_kind("  DEFAULT LIGHT+ "), Some(Theme::Light));
        assert_eq!(builtin_theme_kind("hc"), Some(Theme::HighContrast));
        assert_eq!(builtin_theme_kind(""), None);
        assert_eq!(builtin_theme_kind("not-a-theme"), None);
        assert_eq!(
            find_color_theme(&cloned, "Dark+").map(|theme| theme.id.as_str()),
            Some("dark-modern")
        );
        assert_eq!(find_color_theme_index(&cloned, " "), None);
        assert_eq!(theme_kind_for_ui_theme(Some("vs")), Some(Theme::Light));
        assert_eq!(theme_kind_for_ui_theme(Some("VS-LIGHT")), Some(Theme::Light));
        assert_eq!(theme_kind_for_ui_theme(Some("hc-light")), Some(Theme::Light));
        assert_eq!(theme_kind_for_ui_theme(Some("hc-black")), Some(Theme::HighContrast));
        assert_eq!(theme_kind_for_ui_theme(Some("vs-dark")), Some(Theme::Dark));
        assert_eq!(theme_kind_for_ui_theme(Some("other")), None);
        assert_eq!(theme_kind_for_ui_theme(None), None);
    }

    #[test]
    fn color_theme_caches_css_and_extension_placeholders() {
        let mut vars = BTreeMap::new();
        vars.insert("bg".to_string(), "#010203".to_string());
        vars.insert("fg".to_string(), "#fefefe".to_string());
        let theme = ColorTheme::with_vars(
            "test".to_string(),
            "Test".to_string(),
            Theme::Dark,
            vars,
            None,
            false,
        );
        assert_eq!(theme.css(), "--bg: #010203; --fg: #fefefe; ");
        assert!(Arc::ptr_eq(&theme.css_cache, &theme.clone().css_cache));

        let placeholder = ColorTheme::unloaded(
            "ext.theme".to_string(),
            "%theme%".to_string(),
            Theme::Dark,
            PathBuf::from("/missing/theme.json"),
            PathBuf::from("/missing"),
            "ext".to_string(),
            "%theme%".to_string(),
            "%theme%".to_string(),
            Some("vs-light".to_string()),
        );
        assert!(placeholder.is_unloaded());
        assert!(placeholder.css().is_empty());
        let meta = placeholder.lazy_meta().unwrap().clone();
        let loaded = parse_color_theme_json(
            &serde_json::json!({
                "name": "File Theme",
                "type": "dark",
                "colors": { "editor.background": "#abcdef" }
            }),
            Path::new("/tmp"),
            "ext.theme",
            "%theme%",
            None,
        )
        .unwrap();
        let applied = loaded.apply_contribution(&meta);
        assert!(!applied.is_unloaded());
        assert_eq!(applied.label, "File Theme");
        assert_eq!(applied.kind, Theme::Light);
        assert_eq!(applied.vars.get("bg").map(String::as_str), Some("#abcdef"));
        assert_eq!(applied.css(), render_theme_css(&applied.vars).as_ref());

        let explicit = LazyColorTheme {
            contribution_label: "Manifest Theme".to_string(),
            fallback_label: "Manifest Theme".to_string(),
            ..meta
        };
        let applied = applied.apply_contribution(&explicit);
        assert_eq!(applied.label, "Manifest Theme");
    }

    #[test]
    fn icon_theme_lazy_placeholder_and_contribution_metadata() {
        let meta_theme = IconTheme::unloaded(
            "ext.icons".to_string(),
            "%icons%".to_string(),
            PathBuf::from("/missing/icons.json"),
            PathBuf::from("/missing"),
            "ext".to_string(),
            "%icons%".to_string(),
            "%icons%".to_string(),
        );
        assert!(meta_theme.is_unloaded());
        assert!(meta_theme.definitions.is_empty());
        let meta = meta_theme.lazy_meta().unwrap().clone();
        let loaded = parse_icon_theme_json(
            &serde_json::json!({
                "label": "File Icons",
                "iconDefinitions": { "a": { "fontCharacter": "A" } }
            }),
            Path::new("/tmp"),
            "ext.icons",
            "%icons%",
        )
        .unwrap();
        let applied = loaded.clone().apply_contribution(&meta);
        assert!(!applied.is_unloaded());
        assert_eq!(applied.label, "File Icons");
        let explicit = LazyIconTheme {
            contribution_label: "Manifest Icons".to_string(),
            fallback_label: "Manifest Icons".to_string(),
            ..meta
        };
        assert_eq!(loaded.apply_contribution(&explicit).label, "Manifest Icons");
    }

    #[test]
    fn icon_theme_file_lookup_prefers_longest_suffix_and_caches() {
        let theme = parse_icon_theme_json(
            &serde_json::json!({
                "iconDefinitions": {
                    "rust": { "fontCharacter": "R" },
                    "ts": { "fontCharacter": "T" },
                    "dts": { "fontCharacter": "D" },
                    "gzip": { "fontCharacter": "G" },
                    "tarball": { "fontCharacter": "A" },
                    "broken": {},
                    "lang": { "fontCharacter": "L" },
                    "fallback": { "fontCharacter": "F" }
                },
                "file": "fallback",
                "fileExtensions": {
                    "rs": "rust",
                    "ts": "ts",
                    "d.ts": "dts",
                    "gz": "gzip",
                    "tar.gz": "tarball",
                    "broken": "broken"
                },
                "fileNames": { "special.rs": "broken" },
                "languageIds": { "rust": "lang" }
            }),
            Path::new("/tmp"),
            "ext.icons",
            "Fallback",
        )
        .unwrap();
        let first = theme.file_definition("main.rs", None).unwrap();
        let second = theme.file_definition("main.rs", None).unwrap();
        assert!(std::ptr::eq(first, second));
        assert_eq!(first.font_character.as_deref(), Some("R"));
        assert_eq!(
            theme.file_definition("TYPES.D.TS", None).unwrap().font_character.as_deref(),
            Some("D")
        );
        assert_eq!(
            theme.file_definition("archive.tar.gz", None).unwrap().font_character.as_deref(),
            Some("A")
        );
        assert_eq!(
            theme.file_definition("archive.gz", None).unwrap().font_character.as_deref(),
            Some("G")
        );
        // A nonvisual exact-file match must fall through to the extension.
        assert_eq!(
            theme.file_definition("special.rs", None).unwrap().font_character.as_deref(),
            Some("R")
        );
        assert_eq!(
            theme.file_definition("unknown.xyz", Some("rust")).unwrap().font_character.as_deref(),
            Some("L")
        );
        assert_eq!(
            theme.file_definition("unknown.xyz", Some("other")).unwrap().font_character.as_deref(),
            Some("F")
        );
        assert!(theme.definition("broken").is_none());
        assert!(theme.file_definition("no-extension", None).is_some());
        assert!(theme.file_definition("", None).is_some());
        assert!(theme.file_definition("no-extension", Some("unknown-lang")).is_some());
    }

    #[test]
    fn theme_caches_keep_theme_types_send_and_sync() {
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<ColorTheme>();
        assert_send_sync::<IconTheme>();
    }

    #[test]
    fn builtin_icon_themes_resolve_files_and_folders() {
        let themes = builtin_icon_themes();
        assert!(themes.len() >= 3);
        let classic = find_icon_theme(&themes, "Bucode Classic").unwrap();
        assert!(classic.builtin_badges);
        let rust = classic.file_definition("main.rs", Some("rust")).unwrap();
        assert_eq!(rust.font_family.as_deref(), Some("seti"));
        assert_eq!(rust.font_character.as_deref(), Some("\u{E082}"));
        assert!(rust.glyph_style.as_deref().unwrap().contains("font-family: seti;"));
        assert_eq!(
            classic.file_definition("README.md", None).unwrap().font_character.as_deref(),
            Some("\u{E04D}")
        );
        let glyphs = find_icon_theme(&themes, "Bucode Glyphs").unwrap();
        assert_eq!(glyphs.file_definition("main.rs", Some("rust")).unwrap().font_character.as_deref(), Some("R"));
        assert_eq!(glyphs.file_definition("Cargo.toml", Some("toml")).unwrap().font_character.as_deref(), Some("T"));
        assert_eq!(glyphs.file_definition("app.tsx", None).unwrap().font_color.as_deref(), Some("#3178c6"));
    }

    #[test]
    fn parses_icon_masks_current_color_and_bundled_icon_fonts() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-icon-mask-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("base.svg"), "<svg/>").unwrap();
        std::fs::write(dir.join("mask.svg"), "<svg/>").unwrap();
        let value = serde_json::json!({
            "fonts": [{ "id": "seti", "src": [{ "path": "./seti.woff" }] }],
            "iconDefinitions": {
                "layered": { "iconPath": "./base.svg", "iconMaskPath": "./mask.svg" },
                "mask_only": { "iconMaskPath": "./mask.svg" },
                "glyph": { "fontCharacter": "\\E001", "fontColor": "#519aba" },
                "unknown_font": { "fontCharacter": "A", "fontFamily": "Unbundled" }
            }
        });
        let theme = parse_icon_theme_json(&value, &dir, "ext.icons", "Icons").unwrap();
        assert!(!theme.uses_current_color);
        let layered = theme.definition("layered").unwrap();
        assert!(layered.icon_path_css.is_some());
        assert!(layered.icon_mask_path_css.is_some());
        let mask_only = theme.definition("mask_only").unwrap();
        assert!(mask_only.icon_path_css.is_none());
        assert!(mask_only.icon_mask_path_css.is_some());
        let glyph = theme.definition("glyph").unwrap();
        assert_eq!(glyph.font_family.as_deref(), Some("seti"));
        assert_eq!(glyph.font_character.as_deref(), Some("\u{E001}"));
        assert!(glyph.glyph_style.as_deref().unwrap().contains("font-family: seti;"));
        let unknown = theme.definition("unknown_font").unwrap();
        assert!(unknown.glyph_style.is_none());

        let current = parse_icon_theme_json(
            &serde_json::json!({
                "usesCurrentColor": true,
                "iconDefinitions": { "a": { "iconPath": "./base.svg" } },
                "file": "a"
            }),
            &dir,
            "ext.current",
            "Current",
        )
        .unwrap();
        assert!(current.uses_current_color);
        assert!(current.file_definition("main.rs", None).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn root_aware_icon_theme_loader_rejects_escaped_mask_paths() {
        let base = std::env::temp_dir().join(format!(
            "bucode-icon-mask-root-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("ext");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("icons")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("icons/base.svg"), "<svg/>").unwrap();
        std::fs::write(outside.join("mask.svg"), "<svg/>").unwrap();
        std::fs::write(
            root.join("icons/theme.json"),
            serde_json::to_vec(&serde_json::json!({
                "label": "Icons",
                "iconDefinitions": {
                    "escaped": {
                        "iconPath": "./base.svg",
                        "iconMaskPath": "../../outside/mask.svg"
                    }
                },
                "file": "escaped"
            }))
            .unwrap(),
        )
        .unwrap();
        let theme = load_icon_theme_file_in_root(
            &root.join("icons/theme.json"),
            &root,
            "icons",
            "Icons",
        )
        .unwrap();
        let escaped = theme.definition("escaped").unwrap();
        assert!(escaped.icon_path_css.is_some());
        assert!(escaped.icon_mask_path.is_none());
        assert!(escaped.icon_mask_path_css.is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn parse_color_hex_handles_non_ascii_without_panicking() {
        assert_eq!(parse_color_hex("#abc"), Some((0xaa, 0xbb, 0xcc)));
        assert_eq!(parse_color_hex("#112233"), Some((0x11, 0x22, 0x33)));
        assert!(parse_color_hex("#ééé").is_none());
        assert!(parse_color_hex("é12345").is_none());
        let value = serde_json::json!({
            "name": "Bad Color",
            "colors": { "editor.background": "#ééé" }
        });
        assert!(parse_color_theme_json(&value, Path::new("/tmp"), "bad", "Bad", None).is_ok());
    }

    #[test]
    fn included_base_theme_resolves_its_own_relative_token_colors() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-theme-include-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("base")).unwrap();
        std::fs::create_dir_all(dir.join("child")).unwrap();
        std::fs::write(
            dir.join("base/tokens.json"),
            r##"[{ "scope": "comment", "settings": { "foreground": "#112233" } }]"##,
        )
        .unwrap();
        std::fs::write(
            dir.join("base/theme.json"),
            r#"{ "name": "Base", "type": "dark", "tokenColors": "tokens.json" }"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("child/theme.json"),
            r##"{ "name": "Child", "include": "../base/theme.json", "colors": { "editor.background": "#010203" } }"##,
        )
        .unwrap();
        let theme = load_color_theme_file(&dir.join("child/theme.json"), "child", "Child")
            .unwrap();
        assert_eq!(theme.vars.get("tk-comment").map(String::as_str), Some("#112233"));
        assert_eq!(theme.vars.get("bg").map(String::as_str), Some("#010203"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn icon_glyph_style_rejects_css_injection_from_untrusted_fields() {
        let value = serde_json::json!({
            "iconDefinitions": {
                "bad": {
                    "fontCharacter": "X",
                    "fontColor": "#fff; background: url(https://evil.example/x)",
                    "fontSize": "12px; position: fixed"
                },
                "bad_fn": {
                    "fontCharacter": "F",
                    "fontColor": "url(https://evil.example/x)"
                },
                "good": {
                    "fontCharacter": "Y",
                    "fontColor": "rgba(1, 2, 3, 0.5)",
                    "fontSize": "150%"
                },
                "named": {
                    "fontCharacter": "Z",
                    "fontColor": "red",
                    "fontSize": "1.2em"
                }
            }
        });
        let theme =
            parse_icon_theme_json(&value, Path::new("/tmp"), "ext.icons", "Fallback").unwrap();
        let bad = theme.definition("bad").unwrap();
        assert_eq!(bad.font_color, None);
        assert_eq!(bad.font_size, None);
        let style = bad.glyph_style.as_deref().unwrap();
        assert_eq!(style, "color: #cccccc;");
        assert!(!style.contains("url"));
        assert!(!style.contains("position"));

        let bad_fn = theme.definition("bad_fn").unwrap();
        assert_eq!(bad_fn.font_color, None);
        assert_eq!(bad_fn.glyph_style.as_deref(), Some("color: #cccccc;"));

        let good = theme.definition("good").unwrap();
        assert_eq!(
            good.glyph_style.as_deref(),
            Some("color: rgba(1, 2, 3, 0.5);font-size: 150%;")
        );
        let named = theme.definition("named").unwrap();
        assert_eq!(
            named.glyph_style.as_deref(),
            Some("color: red;font-size: 1.2em;")
        );
    }

    #[test]
    fn root_aware_color_theme_loader_rejects_paths_outside_extension_root() {
        let base = std::env::temp_dir().join(format!(
            "bucode-theme-root-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("ext");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("themes")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join("secret.json"),
            r##"{ "name": "Secret", "colors": { "editor.background": "#010203" } }"##,
        )
        .unwrap();
        std::fs::write(
            outside.join("tokens.json"),
            r##"[{ "scope": "comment", "settings": { "foreground": "#112233" } }]"##,
        )
        .unwrap();
        std::fs::write(
            root.join("themes/tokens.json"),
            r##"[{ "scope": "comment", "settings": { "foreground": "#445566" } }]"##,
        )
        .unwrap();
        std::fs::write(
            root.join("themes/valid.json"),
            r##"{ "name": "Valid", "tokenColors": "tokens.json" }"##,
        )
        .unwrap();
        std::fs::write(
            root.join("themes/escape-include.json"),
            serde_json::to_vec(&serde_json::json!({
                "name": "Escape Include",
                "include": "../../outside/secret.json"
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            root.join("themes/escape-tokens.json"),
            r##"{ "name": "Escape Tokens", "tokenColors": "../../outside/tokens.json" }"##,
        )
        .unwrap();

        let valid = load_color_theme_file_in_root(
            &root.join("themes/valid.json"),
            &root,
            "valid",
            "Valid",
        )
        .unwrap();
        assert_eq!(
            valid.vars.get("tk-comment").map(String::as_str),
            Some("#445566")
        );

        assert!(load_color_theme_file_in_root(
            &root.join("themes/escape-include.json"),
            &root,
            "escape",
            "Escape",
        )
        .is_err());
        assert!(load_color_theme_file_in_root(
            &root.join("themes/escape-tokens.json"),
            &root,
            "escape-tokens",
            "Escape",
        )
        .is_err());
        assert!(load_color_theme_file_in_root(
            &outside.join("secret.json"),
            &root,
            "outside",
            "Outside",
        )
        .is_err());
        assert!(resolve_theme_contribution_path(&outside.join("secret.json"), &root).is_none());
        assert_eq!(
            resolve_theme_contribution_path(&root.join("themes/valid.json"), &root),
            Some(root.join("themes/valid.json").canonicalize().unwrap())
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn root_aware_icon_theme_loader_rejects_escaped_icon_paths() {
        let base = std::env::temp_dir().join(format!(
            "bucode-icon-root-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("ext");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("icons")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("icons/valid.svg"), "<svg/>").unwrap();
        std::fs::write(outside.join("outside.svg"), "<svg/>").unwrap();
        std::fs::write(
            root.join("icons/theme.json"),
            serde_json::to_vec(&serde_json::json!({
                "label": "Icons",
                "iconDefinitions": {
                    "valid": { "iconPath": "./valid.svg" },
                    "relative_escape": { "iconPath": "../../outside/outside.svg" },
                    "absolute_escape": { "iconPath": outside.join("outside.svg").to_string_lossy() }
                },
                "file": "valid"
            }))
            .unwrap(),
        )
        .unwrap();
        let theme = load_icon_theme_file_in_root(
            &root.join("icons/theme.json"),
            &root,
            "icons",
            "Icons",
        )
        .unwrap();
        let valid = theme.definition("valid").unwrap();
        assert!(valid.icon_path.as_ref().is_some_and(|path| path.ends_with("icons/valid.svg")));
        assert!(valid.icon_path_css.is_some());
        assert!(theme.definition("relative_escape").is_none());
        assert!(theme.definition("absolute_escape").is_none());

        #[cfg(unix)]
        {
            let link = root.join("icons/link.svg");
            std::os::unix::fs::symlink(outside.join("outside.svg"), &link).unwrap();
            std::fs::write(
                root.join("icons/link-theme.json"),
                serde_json::to_vec(&serde_json::json!({
                    "label": "Link Icons",
                    "iconDefinitions": { "link": { "iconPath": "./link.svg" } }
                }))
                .unwrap(),
            )
            .unwrap();
            let linked = load_icon_theme_file_in_root(
                &root.join("icons/link-theme.json"),
                &root,
                "link-icons",
                "Link Icons",
            )
            .unwrap();
            assert!(linked.definition("link").is_none());
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn loads_real_vscode_installed_theme_and_icon_theme_files() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let root = PathBuf::from(home).join(".vscode").join("extensions");
        if !root.is_dir() {
            return;
        }
        let mut color_candidates = 0usize;
        let mut color_loaded = 0usize;
        let mut icon_candidates = 0usize;
        let mut icon_loaded = 0usize;
        let mut entries: Vec<_> = std::fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for dir in entries {
            let manifest_path = dir.join("package.json");
            let Ok(text) = std::fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(manifest) = super::super::settings::parse_jsonc(&text) else {
                continue;
            };
            let contributes = manifest.get("contributes");
            if let Some(themes) = contributes.and_then(|c| c.get("themes")).and_then(Value::as_array) {
                for item in themes {
                    let Some(rel) = item.get("path").and_then(Value::as_str) else {
                        continue;
                    };
                    let path = dir.join(rel);
                    if !path.exists() {
                        continue;
                    }
                    color_candidates += 1;
                    if let Ok(theme) = load_color_theme_file(&path, "test", "Test") {
                        if theme.vars.contains_key("bg") && theme.vars.contains_key("tk-keyword") {
                            color_loaded += 1;
                        }
                    }
                    if color_loaded > 0 {
                        break;
                    }
                }
            }
            if let Some(icon_themes) = contributes.and_then(|c| c.get("iconThemes")).and_then(Value::as_array) {
                for item in icon_themes {
                    let Some(rel) = item.get("path").and_then(Value::as_str) else {
                        continue;
                    };
                    let path = dir.join(rel);
                    if !path.exists() {
                        continue;
                    }
                    icon_candidates += 1;
                    if let Ok(theme) = load_icon_theme_file(&path, "test", "Test") {
                        if theme.file_definition("main.ts", Some("typescript")).is_some()
                            || theme.file_definition("main.rs", Some("rust")).is_some()
                        {
                            icon_loaded += 1;
                        }
                    }
                    if icon_loaded > 0 {
                        break;
                    }
                }
            }
            if color_loaded > 0 && icon_loaded > 0 {
                break;
            }
        }
        if color_candidates > 0 {
            assert!(color_loaded > 0, "could not parse any installed VS Code color theme");
        }
        if icon_candidates > 0 {
            assert!(icon_loaded > 0, "could not parse any installed VS Code icon theme");
        }
    }
}
