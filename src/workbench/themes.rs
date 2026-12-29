//! Theme state for the workbench: built-in and extension-contributed color
//! themes and icon themes, plus the small helpers that resolve and apply them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use blenderui::prelude::*;

use crate::model::settings::Theme;
use crate::model::syntax::Language;
use crate::model::theme::{
    ColorTheme, IconDefinition, IconTheme, find_color_theme, find_color_theme_index,
    find_icon_theme, find_icon_theme_index, load_color_theme_file_in_root,
    load_icon_theme_file_in_root, resolve_theme_contribution_path, theme_kind_for_ui_theme,
};

use super::{PalettePayload, Workbench};

const THEME_DECL_CACHE_LIMIT: usize = 64;

#[derive(Default)]
struct ThemeDeclCache {
    entries: HashMap<String, Arc<[blenderui::css::Decl]>>,
}

impl ThemeDeclCache {
    fn shared(&mut self, css: &str) -> Arc<[blenderui::css::Decl]> {
        if let Some(decls) = self.entries.get(css) {
            return Arc::clone(decls);
        }
        use blenderui::css::{Value, parse_declarations};
        let decls: Arc<[blenderui::css::Decl]> = parse_declarations(css)
            .into_iter()
            .map(|mut decl| {
                let tokens: Vec<_> = decl.value.iter().cloned().collect();
                decl.value = Value::Shared(tokens.into());
                decl
            })
            .collect::<Vec<_>>()
            .into();
        if self.entries.len() >= THEME_DECL_CACHE_LIMIT {
            self.entries.clear();
        }
        self.entries.insert(css.to_owned(), Arc::clone(&decls));
        decls
    }
}

thread_local! {
    static THEME_DECL_CACHE: RefCell<ThemeDeclCache> = RefCell::new(ThemeDeclCache::default());
}

/// Parse a theme declaration block into BUI `Decl`s whose token values are
/// shared `Arc`s; cloning them into the element style each frame is cheap
/// (only refcount bumps) instead of reparsing CSS on every render. Parsed
/// blocks are cached by content (bounded) so theme previews and glyph styles
/// reuse `Decl`s too.
pub(super) fn shared_theme_decls(css: &str) -> Arc<[blenderui::css::Decl]> {
    THEME_DECL_CACHE.with(|cache| {
        if let Some(decls) = cache.borrow().entries.get(css) {
            return Arc::clone(decls);
        }
        cache.borrow_mut().shared(css)
    })
}

impl Workbench {
    /// Re-resolve the active color and icon theme from settings. Called after
    /// settings load, palette selection and extension theme discovery.
    pub(super) fn apply_theme_state(&mut self) {
        // A hover preview may point at an extension theme that just went away
        // (or whose label changed); never keep a stale preview active.
        self.clear_theme_preview();
        let color_name = self.settings.color_theme.clone();
        self.ensure_color_theme_loaded(&color_name);
        let icon_name = self.settings.icon_theme.clone();
        self.ensure_icon_theme_loaded(&icon_name);

        let active_color = find_color_theme(&self.builtin_color_themes, &self.settings.color_theme)
            .or_else(|| find_color_theme(&self.extension_color_themes, &self.settings.color_theme))
            .or_else(|| self.builtin_color_themes.first())
            .or_else(|| {
                find_color_theme(crate::model::theme::builtin_color_themes_ref(), "Dark Modern")
            })
            .expect("Dark Modern built-in theme");
        let previous_kind = self.active_color_theme.kind;
        let kind = active_color.kind;
        let color_changed = self.theme_css.is_empty() || self.active_color_theme != *active_color;
        let new_color = color_changed.then(|| active_color.clone());
        self.settings.theme = kind;
        if let Some(active) = new_color {
            let decls = shared_theme_decls(active.css());
            self.theme_css = active.css().to_owned();
            self.theme_decls = decls.as_ref().to_vec();
            self.active_color_theme = active;
        }

        let active_icon = find_icon_theme(&self.builtin_icon_themes, &self.settings.icon_theme)
            .or_else(|| find_icon_theme(&self.extension_icon_themes, &self.settings.icon_theme))
            .or_else(|| self.builtin_icon_themes.first())
            .or_else(|| {
                find_icon_theme(crate::model::theme::builtin_icon_themes_ref(), "Bucode Classic")
            })
            .expect("Bucode Classic built-in icon theme");
        let new_icon = (self.active_icon_theme != *active_icon).then(|| active_icon.clone());
        if let Some(icon) = new_icon {
            self.active_icon_theme = icon;
        }
        if self.active_color_theme.kind != previous_kind {
            self.rebuild_extension_custom_icons();
        }
        self.sync_exthost_theme();
    }

    fn hydrate_extension_color_theme(&mut self, index: usize) -> bool {
        let Some(theme) = self.extension_color_themes.get(index) else {
            return false;
        };
        if !theme.is_unloaded() {
            return true;
        }
        let Some(meta) = theme.lazy_meta().cloned() else {
            return true;
        };
        let Some(path) = theme.path.clone() else {
            return true;
        };
        let id = theme.id.clone();
        match load_color_theme_file_in_root(&path, &meta.root, &id, &meta.fallback_label) {
            Ok(theme) => {
                let theme = theme.apply_contribution(&meta);
                let label = theme.label.clone();
                self.extension_color_themes[index] = theme;
                self.push_output(format!(
                    "Loaded color theme '{label}' from {}",
                    meta.extension_id
                ));
                true
            }
            Err(err) => {
                self.push_output(format!(
                    "Color theme '{}' failed: {err}",
                    meta.contribution_label
                ));
                self.extension_color_themes.remove(index);
                false
            }
        }
    }

    fn hydrate_extension_icon_theme(&mut self, index: usize) -> bool {
        let Some(theme) = self.extension_icon_themes.get(index) else {
            return false;
        };
        if !theme.is_unloaded() {
            return true;
        }
        let Some(meta) = theme.lazy_meta().cloned() else {
            return true;
        };
        let id = theme.id.clone();
        match load_icon_theme_file_in_root(&meta.path, &meta.root, &id, &meta.fallback_label) {
            Ok(theme) => {
                let theme = theme.apply_contribution(&meta);
                let label = theme.label.clone();
                self.extension_icon_themes[index] = theme;
                self.push_output(format!(
                    "Loaded icon theme '{label}' from {}",
                    meta.extension_id
                ));
                true
            }
            Err(err) => {
                self.push_output(format!(
                    "Icon theme '{}' failed: {err}",
                    meta.contribution_label
                ));
                self.extension_icon_themes.remove(index);
                false
            }
        }
    }

    /// Ensure the color theme `name` is hydrated if it is a pending extension
    /// contribution. Built-ins need no load; themes whose manifest labels are
    /// localized (`%...`) or missing are loaded until one matches the name.
    fn ensure_color_theme_loaded(&mut self, name: &str) {
        if find_color_theme(&self.builtin_color_themes, name).is_some() {
            return;
        }
        if let Some(index) = find_color_theme_index(&self.extension_color_themes, name) {
            self.hydrate_extension_color_theme(index);
            return;
        }
        let mut index = 0;
        while index < self.extension_color_themes.len() {
            let unknown_label = {
                let theme = &self.extension_color_themes[index];
                theme.is_unloaded()
                    && theme.lazy_meta().is_some_and(|meta| {
                        meta.contribution_label.is_empty()
                            || meta.contribution_label.starts_with('%')
                    })
            };
            if unknown_label {
                if !self.hydrate_extension_color_theme(index) {
                    continue;
                }
                if find_color_theme(&self.extension_color_themes, name).is_some() {
                    return;
                }
            }
            index += 1;
        }
    }

    fn ensure_icon_theme_loaded(&mut self, name: &str) {
        if find_icon_theme(&self.builtin_icon_themes, name).is_some() {
            return;
        }
        if let Some(index) = find_icon_theme_index(&self.extension_icon_themes, name) {
            self.hydrate_extension_icon_theme(index);
            return;
        }
        let mut index = 0;
        while index < self.extension_icon_themes.len() {
            let unknown_label = {
                let theme = &self.extension_icon_themes[index];
                theme.is_unloaded()
                    && theme.lazy_meta().is_some_and(|meta| {
                        meta.contribution_label.is_empty()
                            || meta.contribution_label.starts_with('%')
                    })
            };
            if unknown_label {
                if !self.hydrate_extension_icon_theme(index) {
                    continue;
                }
                if find_icon_theme(&self.extension_icon_themes, name).is_some() {
                    return;
                }
            }
            index += 1;
        }
    }

    /// Register `contributes.themes` and `contributes.iconThemes` from
    /// discovered extension manifests as lightweight placeholders. JSON files
    /// are read only when a theme is applied or previewed; extensions do not
    /// need to activate for their themes to be listed.
    pub(super) fn load_extension_themes(&mut self) {
        let had_entries = !self.extension_color_themes.is_empty()
            || !self.extension_icon_themes.is_empty();
        let mut color_themes = Vec::new();
        let mut icon_themes = Vec::new();
        for ext in &self.extensions {
            if !ext.enabled {
                continue;
            }
            for contribution in &ext.themes {
                let Some(path) =
                    resolve_theme_contribution_path(&contribution.path, &ext.path)
                else {
                    continue;
                };
                if !path.is_file() {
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
                let label = if !contribution.label.is_empty() && !contribution.label.starts_with('%') {
                    contribution.label.clone()
                } else {
                    fallback.clone()
                };
                let kind = theme_kind_for_ui_theme(contribution.ui_theme.as_deref())
                    .unwrap_or(Theme::Dark);
                color_themes.push(ColorTheme::unloaded(
                    id,
                    label,
                    kind,
                    path,
                    ext.path.clone(),
                    ext.id.clone(),
                    contribution.label.clone(),
                    fallback,
                    contribution.ui_theme.clone(),
                ));
            }
            for contribution in &ext.icon_themes {
                let Some(path) =
                    resolve_theme_contribution_path(&contribution.path, &ext.path)
                else {
                    continue;
                };
                if !path.is_file() {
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
                let label = if !contribution.label.is_empty() && !contribution.label.starts_with('%') {
                    contribution.label.clone()
                } else {
                    fallback.clone()
                };
                icon_themes.push(IconTheme::unloaded(
                    id,
                    label,
                    path,
                    ext.path.clone(),
                    ext.id.clone(),
                    contribution.label.clone(),
                    fallback,
                ));
            }
        }
        let added = !color_themes.is_empty() || !icon_themes.is_empty();
        self.extension_color_themes = color_themes;
        self.extension_icon_themes = icon_themes;
        if added || had_entries {
            self.apply_theme_state();
        }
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
        self.ensure_color_theme_loaded(name);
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
        self.ensure_icon_theme_loaded(name);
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
                let builtin = find_color_theme(&self.builtin_color_themes, id).cloned();
                self.preview_color_theme = if builtin.is_some() {
                    builtin
                } else if let Some(index) = find_color_theme_index(&self.extension_color_themes, id) {
                    if self.hydrate_extension_color_theme(index) {
                        self.extension_color_themes.get(index).cloned()
                    } else {
                        None
                    }
                } else {
                    None
                };
                self.preview_icon_theme = None;
            }
            PalettePayload::IconTheme(id) => {
                let builtin = find_icon_theme(&self.builtin_icon_themes, id).cloned();
                self.preview_icon_theme = if builtin.is_some() {
                    builtin
                } else if let Some(index) = find_icon_theme_index(&self.extension_icon_themes, id) {
                    if self.hydrate_extension_icon_theme(index) {
                        self.extension_icon_themes.get(index).cloned()
                    } else {
                        None
                    }
                } else {
                    None
                };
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
            theme.css().to_owned()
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
        let theme = self.visible_icon_theme();
        if let Some(def) = theme.file_definition(name, lang.lsp_id()) {
            if let Some(el) = icon_definition_element(theme, def) {
                return el;
            }
        }
        super::sidebar::classic_file_icon(lang)
    }

    /// Icon element for a folder row.
    pub(super) fn folder_icon_for(&self, name: &str, expanded: bool) -> Div {
        let theme = self.visible_icon_theme();
        if let Some(def) = theme.folder_definition(name, expanded) {
            if let Some(el) = icon_definition_element(theme, def) {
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

fn mask_layer(path: &str, overlay: bool) -> Option<Div> {
    let decls = super::icons::mask_decls(path)?;
    let mut el = div().class("icon-mask").style(decls.as_ref());
    if overlay {
        el = el.class("icon-mask-overlay");
    }
    Some(el)
}

fn icon_definition_element(theme: &IconTheme, def: &IconDefinition) -> Option<Div> {
    // VS Code semantics:
    // - usesCurrentColor masks the complete iconPath with currentColor.
    // - otherwise iconPath is the base image and iconMaskPath overlays only
    //   its foreground-tinted alpha (or renders alone as a full mask).
    if theme.uses_current_color {
        if let Some(src) = def
            .icon_path_css
            .as_deref()
            .or(def.icon_mask_path_css.as_deref())
        {
            if let Some(mask) = mask_layer(src, false) {
                return Some(div().class("icon").child(mask));
            }
        }
    } else if let Some(src) = def.icon_path_css.as_deref() {
        let mut el = div().class("icon").child(img().src(src.to_string()));
        if let Some(mask_src) = def.icon_mask_path_css.as_deref() {
            if let Some(mask) = mask_layer(mask_src, true) {
                el = el.child(mask);
            }
        }
        return Some(el);
    } else if let Some(mask_src) = def.icon_mask_path_css.as_deref() {
        if let Some(mask) = mask_layer(mask_src, false) {
            return Some(div().class("icon").child(mask));
        }
    }
    if let Some(style) = &def.glyph_style {
        if let Some(glyph) = &def.font_character {
            let decls = shared_theme_decls(style);
            return Some(
                div()
                    .class("icon icon-glyph")
                    .style(decls.as_ref())
                    .child(glyph.clone()),
            );
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_theme_decls_are_cached_by_content_with_shared_tokens() {
        let css = "--bg: #010203; --fg: #fefefe;";
        let first = shared_theme_decls(css);
        let second = shared_theme_decls(css);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.len(), 2);
        assert!(first
            .iter()
            .all(|decl| matches!(decl.value, blenderui::css::Value::Shared(_))));
        let other = shared_theme_decls("--bg: #ffffff;");
        assert!(!Arc::ptr_eq(&first, &other));
        assert_eq!(other.len(), 1);
    }

    #[test]
    fn theme_decl_cache_is_bounded() {
        for index in 0..(THEME_DECL_CACHE_LIMIT + 8) {
            let css = format!("--bg: {index}px;");
            let decls = shared_theme_decls(&css);
            assert_eq!(decls.len(), 1);
        }
        let cache_len = THEME_DECL_CACHE.with(|cache| cache.borrow().entries.len());
        assert!(cache_len <= THEME_DECL_CACHE_LIMIT);
        let css = "--bg: 0px;";
        let first = shared_theme_decls(css);
        let second = shared_theme_decls(css);
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn apply_theme_state_clears_stale_previews() {
        let cfg = std::env::temp_dir().join(format!(
            "bucode-themes-preview-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cfg);
        let mut wb = Workbench::new_with_config(None, Some(cfg.clone()));
        assert!(wb.preview_color_theme.is_none());
        wb.preview_color_theme = wb.builtin_color_themes.first().cloned();
        wb.preview_icon_theme = wb.builtin_icon_themes.first().cloned();
        wb.apply_theme_state();
        assert!(wb.preview_color_theme.is_none());
        assert!(wb.preview_icon_theme.is_none());
        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn load_extension_themes_skips_paths_outside_extension_root() {
        use crate::services::exthost::{
            ExtensionInfo, IconThemeContribution, ThemeContribution,
        };

        let base = std::env::temp_dir().join(format!(
            "bucode-themes-contribution-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("ext");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("themes")).unwrap();
        std::fs::create_dir_all(root.join("icons")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            root.join("themes/valid.json"),
            r##"{ "name": "Valid Theme", "colors": { "editor.background": "#010203" } }"##,
        )
        .unwrap();
        std::fs::write(root.join("icons/valid.svg"), "<svg/>").unwrap();
        std::fs::write(
            root.join("icons/theme.json"),
            r##"{ "label": "Valid Icons", "iconDefinitions": { "a": { "iconPath": "./valid.svg" } }, "file": "a" }"##,
        )
        .unwrap();
        std::fs::write(
            outside.join("evil.json"),
            r##"{ "name": "Evil", "colors": { "editor.background": "#ffffff" } }"##,
        )
        .unwrap();

        let mut wb = Workbench::new_with_config(None, Some(base.join("cfg")));
        let mut ext = ExtensionInfo {
            id: "acme.themes".to_string(),
            enabled: true,
            path: root.clone(),
            ..Default::default()
        };
        ext.themes.push(ThemeContribution {
            id: "acme.valid".to_string(),
            label: "Valid Theme".to_string(),
            path: root.join("themes/valid.json"),
            ..Default::default()
        });
        ext.themes.push(ThemeContribution {
            id: "acme.evil".to_string(),
            label: "Evil Theme".to_string(),
            path: outside.join("evil.json"),
            ..Default::default()
        });
        ext.themes.push(ThemeContribution {
            id: "acme.missing".to_string(),
            label: "Missing Theme".to_string(),
            path: root.join("themes/missing.json"),
            ..Default::default()
        });
        ext.icon_themes.push(IconThemeContribution {
            id: "acme.icons".to_string(),
            label: "Valid Icons".to_string(),
            path: root.join("icons/theme.json"),
            ..Default::default()
        });
        ext.icon_themes.push(IconThemeContribution {
            id: "acme.evil-icons".to_string(),
            label: "Evil Icons".to_string(),
            path: outside.join("evil.json"),
            ..Default::default()
        });
        wb.extensions.push(ext);
        wb.load_extension_themes();
        assert_eq!(wb.extension_color_themes.len(), 1);
        assert_eq!(wb.extension_color_themes[0].label, "Valid Theme");
        assert_eq!(wb.extension_icon_themes.len(), 1);
        assert_eq!(wb.extension_icon_themes[0].label, "Valid Icons");
        drop(wb);
        let _ = std::fs::remove_dir_all(&base);
    }
}
