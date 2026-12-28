//! Theme state for the workbench: built-in and extension-contributed color
//! themes and icon themes, plus the small helpers that resolve and apply them.

use std::path::Path;

use blenderui::prelude::*;

use crate::model::settings::Theme;
use crate::model::syntax::Language;
use crate::model::theme::{
    ColorTheme, IconDefinition, IconTheme, find_color_theme, find_icon_theme,
    load_color_theme_file, load_icon_theme_file,
};

use super::{PalettePayload, Workbench};

/// Parse a theme declaration block into BUI `Decl`s whose token values are
/// shared `Arc`s; cloning them into the element style each frame is cheap
/// (only refcount bumps) instead of reparsing CSS on every render.
pub(super) fn shared_theme_decls(css: &str) -> Vec<blenderui::css::Decl> {
    use blenderui::css::{Value, parse_declarations};
    parse_declarations(css)
        .into_iter()
        .map(|mut decl| {
            let tokens: Vec<_> = decl.value.iter().cloned().collect();
            decl.value = Value::Shared(tokens.into());
            decl
        })
        .collect()
}

impl Workbench {
    /// Re-resolve the active color and icon theme from settings. Called after
    /// settings load, palette selection and extension theme discovery.
    pub(super) fn apply_theme_state(&mut self) {
        let active = find_color_theme(&self.builtin_color_themes, &self.settings.color_theme)
            .or_else(|| find_color_theme(&self.extension_color_themes, &self.settings.color_theme))
            .cloned()
            .or_else(|| self.builtin_color_themes.first().cloned())
            .unwrap_or_else(|| {
                find_color_theme(&crate::model::theme::builtin_color_themes(), "Dark Modern")
                    .cloned()
                    .expect("Dark Modern built-in theme")
            });
        self.settings.theme = active.kind;
        self.theme_css = active.css();
        self.theme_decls = shared_theme_decls(&self.theme_css);
        self.active_color_theme = active;

        let icon = find_icon_theme(&self.builtin_icon_themes, &self.settings.icon_theme)
            .or_else(|| find_icon_theme(&self.extension_icon_themes, &self.settings.icon_theme))
            .cloned()
            .or_else(|| self.builtin_icon_themes.first().cloned())
            .unwrap_or_else(|| {
                find_icon_theme(&crate::model::theme::builtin_icon_themes(), "Bucode Classic")
                    .cloned()
                    .expect("Bucode Classic built-in icon theme")
            });
        self.active_icon_theme = icon;
        self.sync_exthost_theme();
    }

    /// Load `contributes.themes` and `contributes.iconThemes` from discovered
    /// extension manifests. This is filesystem-only: extensions do not need to
    /// activate for their themes to be available.
    pub(super) fn load_extension_themes(&mut self) {
        self.extension_color_themes.clear();
        self.extension_icon_themes.clear();
        let extensions = self.extensions.clone();
        for ext in &extensions {
            if !ext.enabled {
                continue;
            }
            for contribution in &ext.themes {
                if contribution.path.as_os_str().is_empty() {
                    continue;
                }
                let id = if contribution.id.is_empty() {
                    format!("{}.{}", ext.id, crate::model::theme::slugify(&contribution.label))
                } else {
                    contribution.id.clone()
                };
                let fallback = if contribution.label.is_empty() {
                    id.clone()
                } else {
                    contribution.label.clone()
                };
                match load_color_theme_file(&contribution.path, &id, &fallback) {
                    Ok(mut theme) => {
                        // The manifest `uiTheme` hint wins over a missing type.
                        let lower = contribution
                            .ui_theme
                            .as_deref()
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        if lower == "vs" || lower == "vs-light" || lower == "hc-light" {
                            theme.kind = Theme::Light;
                        } else if lower.starts_with("hc") {
                            theme.kind = Theme::HighContrast;
                        } else if lower == "vs-dark" {
                            theme.kind = Theme::Dark;
                        }
                        // Prefer the localized manifest label (what VS Code shows in its
                        // picker) over a raw theme-file `name`.
                        if !contribution.label.is_empty() && !contribution.label.starts_with('%') {
                            theme.label = contribution.label.clone();
                        }
                        let label = theme.label.clone();
                        self.extension_color_themes.push(theme);
                        self.push_output(format!("Loaded color theme '{label}' from {}", ext.id));
                    }
                    Err(err) => {
                        self.push_output(format!("Color theme '{}' failed: {err}", contribution.label));
                    }
                }
            }
            for contribution in &ext.icon_themes {
                if contribution.path.as_os_str().is_empty() {
                    continue;
                }
                let id = if contribution.id.is_empty() {
                    format!("{}.{}", ext.id, crate::model::theme::slugify(&contribution.label))
                } else {
                    contribution.id.clone()
                };
                let fallback = if contribution.label.is_empty() {
                    id.clone()
                } else {
                    contribution.label.clone()
                };
                match load_icon_theme_file(&contribution.path, &id, &fallback) {
                    Ok(mut theme) => {
                        if !contribution.label.is_empty() && !contribution.label.starts_with('%') {
                            theme.label = contribution.label.clone();
                        }
                        let label = theme.label.clone();
                        self.extension_icon_themes.push(theme);
                        self.push_output(format!("Loaded icon theme '{label}' from {}", ext.id));
                    }
                    Err(err) => {
                        self.push_output(format!("Icon theme '{}' failed: {err}", contribution.label));
                    }
                }
            }
        }
        self.apply_theme_state();
    }

    /// All selectable color themes: built-ins first, then extension themes.
    pub fn color_theme_list(&self) -> Vec<ColorTheme> {
        self.builtin_color_themes
            .iter()
            .chain(self.extension_color_themes.iter())
            .cloned()
            .collect()
    }

    /// All selectable icon themes: built-ins first, then extension themes.
    pub fn icon_theme_list(&self) -> Vec<IconTheme> {
        self.builtin_icon_themes
            .iter()
            .chain(self.extension_icon_themes.iter())
            .cloned()
            .collect()
    }

    /// Select a color theme by id or label, persisting `workbench.colorTheme`.
    pub fn select_color_theme(&mut self, name: &str) -> bool {
        let resolved = find_color_theme(&self.builtin_color_themes, name)
            .or_else(|| find_color_theme(&self.extension_color_themes, name))
            .cloned();
        let Some(theme) = resolved else {
            self.status_message = Some(format!("Unknown color theme: {name}"));
            return false;
        };
        self.settings.color_theme = theme.label.clone();
        self.settings.theme = theme.kind;
        self.clear_theme_preview();
        let _ = crate::model::settings::write_user_setting(
            &self.config_dir,
            "workbench.colorTheme",
            serde_json::Value::String(theme.label.clone()),
        );
        self.apply_theme_state();
        self.status_message = Some(format!("Color theme: {}", theme.label));
        true
    }

    /// Select an icon theme by id or label, persisting `workbench.iconTheme`.
    pub fn select_icon_theme(&mut self, name: &str) -> bool {
        let resolved = find_icon_theme(&self.builtin_icon_themes, name)
            .or_else(|| find_icon_theme(&self.extension_icon_themes, name))
            .cloned();
        let Some(theme) = resolved else {
            self.status_message = Some(format!("Unknown icon theme: {name}"));
            return false;
        };
        self.settings.icon_theme = theme.label.clone();
        self.preview_icon_theme = None;
        let _ = crate::model::settings::write_user_setting(
            &self.config_dir,
            "workbench.iconTheme",
            serde_json::Value::String(theme.label.clone()),
        );
        self.apply_theme_state();
        self.status_message = Some(format!("File icon theme: {}", theme.label));
        true
    }

    /// Preview the theme referenced by a palette row (called on hover). The
    /// preview is visual only; settings and persistence are untouched.
    pub(crate) fn preview_palette_payload(&mut self, payload: &PalettePayload) {
        match payload {
            PalettePayload::Theme(kind) => {
                let name = match *kind {
                    Theme::Dark => "dark-modern",
                    Theme::Light => "light-modern",
                    Theme::HighContrast => "high-contrast",
                };
                self.preview_color_theme = self
                    .builtin_color_themes
                    .iter()
                    .find(|t| t.id == name)
                    .cloned();
                self.preview_icon_theme = None;
            }
            PalettePayload::NamedColorTheme(id) => {
                self.preview_color_theme = find_color_theme(&self.builtin_color_themes, id)
                    .or_else(|| find_color_theme(&self.extension_color_themes, id))
                    .cloned();
                self.preview_icon_theme = None;
            }
            PalettePayload::IconTheme(id) => {
                self.preview_icon_theme = find_icon_theme(&self.builtin_icon_themes, id)
                    .or_else(|| find_icon_theme(&self.extension_icon_themes, id))
                    .cloned();
                self.preview_color_theme = None;
            }
            _ => self.clear_theme_preview(),
        }
    }

    pub(crate) fn clear_theme_preview(&mut self) {
        self.preview_color_theme = None;
        self.preview_icon_theme = None;
    }

    /// Effective color theme for rendering (hover preview wins temporarily).
    pub(crate) fn rendered_color_theme(&self) -> &ColorTheme {
        self.preview_color_theme
            .as_ref()
            .unwrap_or(&self.active_color_theme)
    }

    /// CSS declaration block for the effective color theme.
    pub fn rendered_theme_css(&self) -> String {
        if let Some(theme) = &self.preview_color_theme {
            theme.css()
        } else {
            self.theme_css.clone()
        }
    }

    fn visible_icon_theme(&self) -> &IconTheme {
        self.preview_icon_theme
            .as_ref()
            .unwrap_or(&self.active_icon_theme)
    }

    /// Icon element for a file row/tab. Uses the active icon theme's best
    /// match; falls back to the classic colored language badges when the theme
    /// has no definition (or only an unloaded custom icon font).
    pub(super) fn file_icon_for(&self, lang: Language, _path: Option<&Path>, name: &str) -> Div {
        if let Some(def) = self
            .visible_icon_theme()
            .file_definition(name, lang.lsp_id())
        {
            if let Some(el) = icon_definition_element(def) {
                return el;
            }
        }
        super::sidebar::classic_file_icon(lang)
    }

    /// Icon element for a folder row.
    pub(super) fn folder_icon_for(&self, name: &str, expanded: bool) -> Div {
        if let Some(def) = self.visible_icon_theme().folder_definition(name, expanded) {
            if let Some(el) = icon_definition_element(def) {
                return el;
            }
        }
        let src = if expanded {
            "assets/icons/folder-open.svg"
        } else {
            "assets/icons/folder.svg"
        };
        div().class("icon").child(img().src(src))
    }
}

fn icon_definition_element(def: &IconDefinition) -> Option<Div> {
    if let Some(path) = &def.icon_path {
        if path.exists() {
            return Some(
                div()
                    .class("icon")
                    .child(img().src(path.to_string_lossy().into_owned())),
            );
        }
    }
    if let Some(glyph) = &def.font_character {
        if glyph.is_empty() {
            return None;
        }
        // Custom icon fonts (VS Code's codicon/Seti `.woff`) are not loaded
        // into BUI; private-use glyphs from such a font would render as
        // missing boxes, so fall back to the built-in language badges instead.
        if def.font_family.is_some()
            || glyph
                .chars()
                .all(|c| ('\u{e000}'..='\u{f8ff}').contains(&c) || c.is_control())
        {
            return None;
        }
        let mut style = String::from("color: ");
        style.push_str(def.font_color.as_deref().unwrap_or("#cccccc"));
        style.push(';');
        if let Some(size) = &def.font_size {
            style.push_str("font-size: ");
            style.push_str(size);
            style.push(';');
        }
        if let Some(family) = &def.font_family {
            style.push_str("font-family: ");
            style.push_str(family);
            style.push(';');
        }
        return Some(
            div()
                .class("icon icon-glyph")
                .style(style)
                .child(glyph.clone()),
        );
    }
    None
}
