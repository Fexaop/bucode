//! VS Code-style Settings editor page: search bar, User/Workspace scope tabs,
//! category sections and setting rows with switches/dropdown-like controls.

use blenderui::prelude::*;
use serde_json::{Value, json};

use crate::model::settings::{
    user_settings_path, workspace_settings_path, write_user_setting, write_workspace_setting,
};

use super::icons;
use super::{FocusArea, InputPurpose, Overlay, PaletteMode, SettingsScope, Workbench};

fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let hay = haystack.as_bytes();
        let needle = needle_lower.as_bytes();
        if needle.len() > hay.len() {
            return false;
        }
        return hay.windows(needle.len()).any(|window| {
            window
                .iter()
                .zip(needle)
                .all(|(byte, expected)| byte.to_ascii_lowercase() == *expected)
        });
    }
    haystack.to_lowercase().contains(needle_lower)
}

const MAX_SETTINGS_QUERY_CHARS: usize = 256;

/// First argument of `workbench.action.openSettings`: usually a query string,
/// or an object carrying `query`.
pub(super) fn open_settings_query_arg(args: &[Value]) -> Option<String> {
    let raw = match args.first()? {
        Value::String(query) => query.as_str(),
        Value::Object(map) => map.get("query").and_then(Value::as_str)?,
        _ => return None,
    };
    let query: String = raw.trim().chars().take(MAX_SETTINGS_QUERY_CHARS).collect();
    (!query.is_empty()).then_some(query)
}

/// Settings that accept `"[lang]"` override blocks and therefore remain
/// visible while a `@lang:<id>` filter is active.
const LANGUAGE_OVERRIDABLE_KEYS: &[&str] = &[
    "editor.wordWrap",
    "editor.minimap.enabled",
    "editor.minimap.size",
    "editor.minimap.showSlider",
    "editor.minimap.maxColumn",
    "editor.lineNumbers",
    "breadcrumbs.enabled",
    "editor.formatOnSave",
    "files.trimTrailingWhitespace",
    "files.trimTrailingWhitespaceInRegexAndStrings",
    "files.trimFinalNewlines",
    "files.insertFinalNewline",
];

/// Parsed VS Code-style Settings search query. `query` passed in must already
/// be trimmed and lowercased once per frame.
#[derive(Debug, Default)]
struct SettingsQuery {
    id: Option<String>,
    modified_only: bool,
    language: Option<String>,
    terms: Vec<String>,
}

fn parse_settings_query(query: &str) -> SettingsQuery {
    let mut out = SettingsQuery::default();
    for token in query.split_whitespace() {
        if let Some(id) = token.strip_prefix("@id:") {
            if !id.is_empty() {
                out.id = Some(id.to_string());
            }
        } else if token == "@modified" {
            out.modified_only = true;
        } else if let Some(lang) = token.strip_prefix("@lang:") {
            if !lang.is_empty() {
                out.language = Some(lang.to_string());
            }
        } else if token.starts_with('@') {
            // Unknown filter tokens are ignored, matching VS Code's
            // forward-compatible search behavior.
        } else {
            out.terms.push(token.to_string());
        }
    }
    out
}

impl SettingsQuery {
    fn matches(&self, label: &str, desc: &str, key: &str, modified: bool) -> bool {
        if self.modified_only && !modified {
            return false;
        }
        if self.language.is_some() && !LANGUAGE_OVERRIDABLE_KEYS.contains(&key) {
            return false;
        }
        if let Some(id) = &self.id {
            if !contains_ignore_case(key, id) {
                return false;
            }
        }
        self.terms.iter().all(|term| {
            contains_ignore_case(label, term)
                || contains_ignore_case(desc, term)
                || contains_ignore_case(key, term)
        })
    }
}

/// Drop `@lang:...` tokens from a search query (used by the language chip's
/// clear affordance).
fn clear_language_filters(query: &str) -> String {
    query
        .split_whitespace()
        .filter(|token| !token.to_ascii_lowercase().starts_with("@lang:"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Convenience wrapper for tests without modified metadata. Treats the row
/// as modified so `@modified` does not filter it out; UI rendering uses
/// [`SettingsQuery::matches`] with real scope state.
#[cfg(test)]
fn setting_matches(query: &str, label: &str, desc: &str, key: &str) -> bool {
    parse_settings_query(query).matches(label, desc, key, true)
}

impl Workbench {
    pub fn open_settings_view(&mut self, cx: &mut Context<Self>) {
        self.collapse_split_for_global_view();
        self.settings_open = true;
        self.keybindings_open = false;
        self.keybinding_recording = None;
        self.active_webview = None;
        self.diff_editor = None;
        self.merge_editor = None;
        self.focus = FocusArea::Settings;
        cx.notify();
    }

    pub(super) fn settings_key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers;
        match key {
            "Escape" => {
                if !self.settings_query.is_empty() {
                    self.settings_query.clear();
                } else {
                    self.settings_open = false;
                    self.focus = FocusArea::Editor;
                }
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    super::delete_word_backward(&mut self.settings_query);
                } else {
                    self.settings_query.pop();
                }
            }
            "space" if !mods.control && !mods.alt => {
                self.settings_query.push(' ');
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            self.settings_query.push_str(ch);
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    pub(super) fn write_setting_in_scope(
        &mut self,
        scope: SettingsScope,
        key: &str,
        value: Value,
        cx: &mut Context<Self>,
    ) {
        self.write_setting_target(scope, None, key, value, cx);
    }

    /// Write a setting to the selected scope, optionally under a `"[lang]"`
    /// override block.
    pub(super) fn write_setting_target(
        &mut self,
        scope: SettingsScope,
        language: Option<&str>,
        key: &str,
        value: Value,
        cx: &mut Context<Self>,
    ) {
        use crate::model::settings::{
            write_user_setting_language, write_workspace_setting_language,
        };
        let result = match (scope, language) {
            (SettingsScope::User, Some(lang)) => {
                write_user_setting_language(&self.config_dir, lang, key, value)
            }
            (SettingsScope::User, None) => {
                write_user_setting(&self.config_dir, key, value)
            }
            (SettingsScope::Workspace, Some(lang)) => match self.workspace.root.as_deref() {
                Some(root) => write_workspace_setting_language(root, lang, key, value),
                None => Err("Open a folder to edit workspace settings".to_string()),
            },
            (SettingsScope::Workspace, None) => match self.workspace.root.as_deref() {
                Some(root) => write_workspace_setting(root, key, value),
                None => Err("Open a folder to edit workspace settings".to_string()),
            },
        };
        match result {
            Ok(()) => {
                self.reload_config();
                self.status_message = Some(match language {
                    Some(lang) => format!(
                        "Updated {} [{lang}] setting: {key}",
                        match scope {
                            SettingsScope::User => "user",
                            SettingsScope::Workspace => "workspace",
                        }
                    ),
                    None => format!(
                        "Updated {} setting: {key}",
                        match scope {
                            SettingsScope::User => "user",
                            SettingsScope::Workspace => "workspace",
                        }
                    ),
                });
            }
            Err(err) => {
                self.status_message = Some(format!("Setting update failed: {err}"));
            }
        }
        cx.notify();
    }

    /// Reset a setting in the selected scope, or remove its `"[lang]"`
    /// override when a language target is active.
    pub(super) fn reset_setting_target(
        &mut self,
        scope: SettingsScope,
        language: Option<&str>,
        key: &str,
        cx: &mut Context<Self>,
    ) {
        use crate::model::settings::{
            delete_user_setting_language, delete_workspace_setting_language,
        };
        let result = match (scope, language) {
            (SettingsScope::User, Some(lang)) => {
                delete_user_setting_language(&self.config_dir, lang, key)
            }
            (SettingsScope::User, None) => {
                crate::model::settings::delete_user_setting(&self.config_dir, key)
            }
            (SettingsScope::Workspace, Some(lang)) => match self.workspace.root.as_deref() {
                Some(root) => delete_workspace_setting_language(root, lang, key),
                None => Err("Open a folder to edit workspace settings".to_string()),
            },
            (SettingsScope::Workspace, None) => match self.workspace.root.as_deref() {
                Some(root) => crate::model::settings::delete_workspace_setting(root, key),
                None => Err("Open a folder to edit workspace settings".to_string()),
            },
        };
        match result {
            Ok(()) => {
                self.reload_config();
                self.status_message = Some(match language {
                    Some(lang) => format!("Reset [{lang}] setting: {key}"),
                    None => format!("Reset setting: {key}"),
                });
            }
            Err(err) => {
                self.status_message = Some(format!("Setting reset failed: {err}"));
            }
        }
        cx.notify();
    }

    fn setting_control(
        &self,
        scope: SettingsScope,
        language: Option<&str>,
        key: &'static str,
        modified: bool,
        control: Div,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut out = div().class("setting-control").child(control);
        if modified {
            let reset_language = language.map(str::to_string);
            out = out.child(
                div()
                    .id(format!("settings-reset-{key}"))
                    .class("setting-reset")
                    .title("Reset setting")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.reset_setting_target(scope, reset_language.as_deref(), key, cx);
                    }))
                    .child(icons::icon(icons::DISCARD)),
            );
        }
        out
    }

    fn setting_row_class(modified: bool) -> &'static str {
        if modified {
            "setting-row modified"
        } else {
            "setting-row"
        }
    }

    fn setting_title(label: &str, modified: bool) -> Div {
        let mut title = div().class("setting-title").child(label.to_string());
        if modified {
            title = title.child(span().class("setting-modified-dot"));
        }
        title
    }

    /// Full VS Code-like Settings page rendered in the editor area.
    pub(crate) fn render_settings_view(&mut self, cx: &mut Context<Self>) -> Div {
        let scope = self.settings_scope;
        let query = self.settings_query.trim().to_lowercase();
        let parsed_query = parse_settings_query(&query);
        let language = parsed_query.language.clone();
        let s = &self.settings;
        let has_workspace = self.workspace.root.is_some();

        let scope_button = |id: &'static str, label: &'static str, target: SettingsScope, active: bool, cx: &mut Context<Self>| {
            div()
                .id(id)
                .class(if active {
                    "settings-scope-tab active"
                } else {
                    "settings-scope-tab"
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings_scope = target;
                    this.focus = FocusArea::Settings;
                    cx.notify();
                }))
                .child(label)
        };

        let mut search = span().class("settings-search");
        if self.settings_query.is_empty() {
            search = search.class("settings-search placeholder").child("Search settings");
        } else {
            search = search.child(self.settings_query.clone());
        }
        if self.focus == FocusArea::Settings {
            search = search.child(span().class("caret").child(""));
        }
        let search_box = div()
            .id("settings-search")
            .class(if self.focus == FocusArea::Settings {
                "settings-search-box focus"
            } else {
                "settings-search-box"
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.focus = FocusArea::Settings;
                cx.notify();
            }))
            .child(icons::icon_class(icons::SEARCH, "settings-search-icon"))
            .child(search);

        let scope_path = match scope {
            SettingsScope::User => user_settings_path(&self.config_dir),
            SettingsScope::Workspace => match self.workspace.root.as_ref() {
                Some(root) => workspace_settings_path(root),
                None => workspace_settings_path(std::path::Path::new("")),
            },
        };
        // Read the selected scope once per frame; rows only need presence
        // checks for modified indicators and reset affordances. When a
        // `@lang:` filter is active the modified state reflects the
        // `"[lang]"` override block in the selected scope.
        let scope_values = crate::model::settings::settings_file_values(&scope_path);
        let modified_for = |key: &str| {
            if let Some(lang) = language.as_deref() {
                crate::model::settings::value_language_setting(&scope_values, lang, key).is_some()
            } else {
                crate::model::settings::value_has_setting(&scope_values, key)
            }
        };
        let row_matches = |label: &str, desc: &str, key: &str| {
            parsed_query.matches(label, desc, key, modified_for(key))
        };

        let mut page = div().id("settings-page").class("settings-page");
        page = page.child(
            div()
                .class("settings-topbar")
                .child(div().class("settings-heading").child("Settings"))
                .child(
                    div()
                        .id("settings-open-json")
                        .class("settings-json-btn")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.execute_command("preferences.open_settings", window, cx);
                        }))
                        .child("Open Settings (JSON)"),
                ),
        );
        let mut search_row = div()
            .class("settings-search-row")
            .child(search_box);
        if let Some(lang) = language.as_deref() {
            search_row = search_row.child(
                div()
                    .id("settings-language-chip")
                    .class("settings-language-chip")
                    .child(format!("[{lang}]"))
                    .child(
                        div()
                            .id("settings-language-clear")
                            .class("setting-reset")
                            .title("Clear language filter")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.settings_query =
                                    clear_language_filters(&this.settings_query);
                                cx.notify();
                            }))
                            .child("×"),
                    ),
            );
        }
        search_row = search_row.child(
            div()
                .class("settings-scope-tabs")
                .child(scope_button(
                    "settings-scope-user",
                    "User",
                    SettingsScope::User,
                    scope == SettingsScope::User,
                    cx,
                ))
                .child(scope_button(
                    "settings-scope-workspace",
                    "Workspace",
                    SettingsScope::Workspace,
                    scope == SettingsScope::Workspace,
                    cx,
                )),
        );
        page = page.child(search_row);
        let scope_hint = match language.as_deref() {
            Some(lang) => format!(
                "{} — {} · Language override [{lang}]",
                match scope {
                    SettingsScope::User => "User settings",
                    SettingsScope::Workspace => "Workspace settings",
                },
                scope_path.display()
            ),
            None => format!(
                "{} — {}",
                match scope {
                    SettingsScope::User => "User settings",
                    SettingsScope::Workspace => "Workspace settings",
                },
                scope_path.display()
            ),
        };
        page = page.child(
            div()
                .class("settings-scope-hint")
                .child(scope_hint),
        );

        let mut content = div().id("settings-content").class("settings-content");

        // ---- Appearance ---------------------------------------------------
        let mut rows: Vec<Div> = Vec::new();
        if row_matches("Color Theme", "Sets the color theme of the workbench.", "workbench.colorTheme") {
            let modified = modified_for("workbench.colorTheme");
            let row = div()
                .id("settings-row-color-theme")
                .class(Self::setting_row_class(modified))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_palette(PaletteMode::ColorTheme);
                    cx.notify();
                }))
                .child(
                    div()
                        .class("setting-info")
                        .child(Self::setting_title("Color Theme", modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child("Specifies the color theme used in the workbench."),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                "workbench.colorTheme",
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(self.active_color_theme.label.clone()))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        if row_matches("File Icon Theme", "Specifies the file icon theme used in the workbench.", "workbench.iconTheme") {
            let modified = modified_for("workbench.iconTheme");
            let row = div()
                .id("settings-row-icon-theme")
                .class(Self::setting_row_class(modified))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_palette(PaletteMode::IconTheme);
                    cx.notify();
                }))
                .child(
                    div()
                        .class("setting-info")
                        .child(Self::setting_title("File Icon Theme", modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child("Specifies the file icon theme used in the workbench."),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                "workbench.iconTheme",
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(self.active_icon_theme.label.clone()))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        if row_matches("Menu Bar Visibility",
            "Controls the visibility of the menu bar.",
            "window.menuBarVisibility",
        ) {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-menu-bar",
                "Menu Bar Visibility",
                "Controls the visibility of the menu bar.",
                "window.menuBarVisibility",
                modified_for("window.menuBarVisibility"),
                s.menu_bar_visible(),
                false,
                cx,
            ));
        }
        if row_matches("Activity Bar Visibility",
            "Controls whether the activity bar is visible.",
            "workbench.activityBar.visible",
        ) {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-activity-bar",
                "Activity Bar Visibility",
                "Controls whether the activity bar is visible.",
                "workbench.activityBar.visible",
                modified_for("workbench.activityBar.visible"),
                s.activity_bar_visible,
                false,
                cx,
            ));
        }
        if row_matches("Status Bar Visibility",
            "Controls whether the status bar is visible.",
            "workbench.statusBar.visible",
        ) {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-status-bar",
                "Status Bar Visibility",
                "Controls whether the status bar is visible.",
                "workbench.statusBar.visible",
                modified_for("workbench.statusBar.visible"),
                s.status_bar_visible,
                false,
                cx,
            ));
        }
        if !rows.is_empty() {
            let mut cat = div().class("settings-category").child(
                div().class("settings-category-title").child("Appearance"),
            );
            for row in rows {
                cat = cat.child(row);
            }
            content = content.child(cat);
        }

        // ---- Editor -------------------------------------------------------
        let mut rows: Vec<Div> = Vec::new();
        for (id, label, desc, key, value, string_value) in [
            (
                "settings-row-word-wrap",
                "Word Wrap",
                "Controls how the editor wraps long lines.",
                "editor.wordWrap",
                s.word_wrap,
                true,
            ),
            (
                "settings-row-minimap",
                "Minimap",
                "Controls whether the minimap is shown.",
                "editor.minimap.enabled",
                s.minimap,
                false,
            ),
            (
                "settings-row-line-numbers",
                "Line Numbers",
                "Controls whether line numbers are shown in the editor.",
                "editor.lineNumbers",
                s.line_numbers,
                true,
            ),
            (
                "settings-row-breadcrumbs",
                "Breadcrumbs",
                "Controls whether breadcrumbs are shown above the editor.",
                "breadcrumbs.enabled",
                s.breadcrumbs,
                false,
            ),
        ] {
            if row_matches(label, desc, key) {
                rows.push(self.bool_setting_row(
                    scope,
                    language.as_deref(),
                    id,
                    label,
                    desc,
                    key,
                    modified_for(key),
                    value,
                    string_value,
                    cx,
                ));
            }
        }
        if row_matches(
            "Minimap Size",
            "Controls the size of the minimap.",
            "editor.minimap.size",
        ) {
            let modified = modified_for("editor.minimap.size");
            let current = language
                .as_deref()
                .and_then(|lang| self.settings.language_value(lang, "editor.minimap.size"))
                .and_then(Value::as_str)
                .and_then(crate::model::settings::MinimapSize::parse)
                .unwrap_or(self.settings.minimap_size);
            let click_language = language.clone();
            let row = div()
                .id("settings-row-minimap-size")
                .class(Self::setting_row_class(modified))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let current = click_language
                        .as_deref()
                        .and_then(|lang| this.settings.language_value(lang, "editor.minimap.size"))
                        .and_then(Value::as_str)
                        .and_then(crate::model::settings::MinimapSize::parse)
                        .unwrap_or(this.settings.minimap_size);
                    let next = match current {
                        crate::model::settings::MinimapSize::Proportional => {
                            crate::model::settings::MinimapSize::Fill
                        }
                        crate::model::settings::MinimapSize::Fill => {
                            crate::model::settings::MinimapSize::Fit
                        }
                        crate::model::settings::MinimapSize::Fit => {
                            crate::model::settings::MinimapSize::Proportional
                        }
                    };
                    this.write_setting_target(
                        scope,
                        click_language.as_deref(),
                        "editor.minimap.size",
                        json!(next.as_str()),
                        cx,
                    );
                }))
                .child(
                    div()
                        .class("setting-info")
                        .child(Self::setting_title("Minimap Size", modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child("Controls the size of the minimap."),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                "editor.minimap.size",
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(current.label()))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        if row_matches(
            "Minimap Show Slider",
            "Controls whether the minimap slider is shown.",
            "editor.minimap.showSlider",
        ) {
            let modified = modified_for("editor.minimap.showSlider");
            let current = language
                .as_deref()
                .and_then(|lang| {
                    self.settings
                        .language_value(lang, "editor.minimap.showSlider")
                })
                .and_then(Value::as_str)
                .and_then(crate::model::settings::MinimapSlider::parse)
                .unwrap_or(self.settings.minimap_show_slider);
            let click_language = language.clone();
            let row = div()
                .id("settings-row-minimap-show-slider")
                .class(Self::setting_row_class(modified))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let current = click_language
                        .as_deref()
                        .and_then(|lang| {
                            this.settings
                                .language_value(lang, "editor.minimap.showSlider")
                        })
                        .and_then(Value::as_str)
                        .and_then(crate::model::settings::MinimapSlider::parse)
                        .unwrap_or(this.settings.minimap_show_slider);
                    let next = match current {
                        crate::model::settings::MinimapSlider::Mouseover => {
                            crate::model::settings::MinimapSlider::Always
                        }
                        crate::model::settings::MinimapSlider::Always => {
                            crate::model::settings::MinimapSlider::Never
                        }
                        crate::model::settings::MinimapSlider::Never => {
                            crate::model::settings::MinimapSlider::Mouseover
                        }
                    };
                    this.write_setting_target(
                        scope,
                        click_language.as_deref(),
                        "editor.minimap.showSlider",
                        json!(next.as_str()),
                        cx,
                    );
                }))
                .child(
                    div()
                        .class("setting-info")
                        .child(Self::setting_title("Minimap Show Slider", modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child("Controls whether the minimap slider is shown."),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                "editor.minimap.showSlider",
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(current.label()))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        if row_matches(
            "Minimap Max Column",
            "Sets the maximum number of columns the minimap shows.",
            "editor.minimap.maxColumn",
        ) {
            let modified = modified_for("editor.minimap.maxColumn");
            let current = language
                .as_deref()
                .and_then(|lang| self.settings.language_value(lang, "editor.minimap.maxColumn"))
                .and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(20, 500))
                .unwrap_or(self.settings.minimap_max_column);
            let click_language = language.clone();
            let row = div()
                .id("settings-row-minimap-max-column")
                .class(Self::setting_row_class(modified))
                .on_click(cx.listener(move |this, _, _, cx| {
                    const STEPS: [usize; 5] = [60, 80, 120, 160, 240];
                    let current = click_language
                        .as_deref()
                        .and_then(|lang| {
                            this.settings
                                .language_value(lang, "editor.minimap.maxColumn")
                        })
                        .and_then(Value::as_u64)
                        .map(|n| (n as usize).clamp(20, 500))
                        .unwrap_or(this.settings.minimap_max_column);
                    let idx = STEPS
                        .iter()
                        .position(|v| *v == current)
                        .unwrap_or(2);
                    let next = STEPS[(idx + 1) % STEPS.len()];
                    this.write_setting_target(
                        scope,
                        click_language.as_deref(),
                        "editor.minimap.maxColumn",
                        json!(next),
                        cx,
                    );
                }))
                .child(
                    div()
                        .class("setting-info")
                        .child(Self::setting_title("Minimap Max Column", modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child("Sets the maximum number of columns the minimap shows."),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                "editor.minimap.maxColumn",
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(current.to_string()))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        if !rows.is_empty() {
            let mut cat = div().class("settings-category").child(
                div().class("settings-category-title").child("Editor"),
            );
            for row in rows {
                cat = cat.child(row);
            }
            content = content.child(cat);
        }

        // ---- Files --------------------------------------------------------
        let mut rows: Vec<Div> = Vec::new();
        if row_matches("Auto Save", "Controls auto save of editors that have unsaved changes.", "files.autoSave") {
            let modified = modified_for("files.autoSave");
            let row = div()
                .id("settings-row-auto-save")
                .class(Self::setting_row_class(modified))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let next = match this.settings.auto_save.as_str() {
                        "off" => "afterDelay",
                        "afterDelay" => "onFocusChange",
                        _ => "off",
                    };
                    this.write_setting_in_scope(scope, "files.autoSave", json!(next), cx);
                }))
                .child(
                    div()
                        .class("setting-info")
                        .child(Self::setting_title("Auto Save", modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child("Controls auto save of editors that have unsaved changes."),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                "files.autoSave",
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(s.auto_save.clone()))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        if row_matches("Auto Save Delay", "Controls the delay in milliseconds after which an editor with unsaved changes is saved.", "files.autoSaveDelay") {
            let value = s.auto_save_delay_ms;
            let modified = modified_for("files.autoSaveDelay");
            let row = div()
                .id("settings-row-auto-save-delay")
                .class(Self::setting_row_class(modified))
                .on_click(cx.listener(move |this, _, _, cx| {
                    const STEPS: [u64; 5] = [250, 500, 1000, 2000, 5000];
                    let current = this.settings.auto_save_delay_ms;
                    let idx = STEPS.iter().position(|v| *v == current).unwrap_or(2);
                    let next = STEPS[(idx + 1) % STEPS.len()];
                    this.write_setting_in_scope(scope, "files.autoSaveDelay", json!(next), cx);
                }))
                .child(
                    div()
                        .class("setting-info")
                        .child(Self::setting_title("Auto Save Delay", modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child("Controls the delay in milliseconds after which an editor with unsaved changes is saved."),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                "files.autoSaveDelay",
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(format!("{value} ms")))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        if row_matches("Format On Save", "Formats a file on save using the active language server.", "editor.formatOnSave") {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-format-on-save",
                "Format On Save",
                "Formats a file on save using the active language server.",
                "editor.formatOnSave",
                modified_for("editor.formatOnSave"),
                s.format_on_save,
                false,
                cx,
            ));
        }
        if row_matches("Trim Trailing Whitespace", "Trims trailing whitespace when saving a file.", "files.trimTrailingWhitespace") {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-trim-trailing-whitespace",
                "Trim Trailing Whitespace",
                "Trims trailing whitespace when saving a file.",
                "files.trimTrailingWhitespace",
                modified_for("files.trimTrailingWhitespace"),
                s.trim_trailing_whitespace,
                false,
                cx,
            ));
        }
        if row_matches("Trim Trailing Whitespace In Regex And Strings", "Removes trailing whitespace from multiline strings and regexes on save or when running Trim Trailing Whitespace.", "files.trimTrailingWhitespaceInRegexAndStrings") {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-trim-trailing-whitespace-regex-strings",
                "Trim Trailing Whitespace In Regex And Strings",
                "Removes trailing whitespace from multiline strings and regexes on save or when running Trim Trailing Whitespace.",
                "files.trimTrailingWhitespaceInRegexAndStrings",
                modified_for("files.trimTrailingWhitespaceInRegexAndStrings"),
                s.trim_trailing_whitespace_in_regex_and_strings,
                false,
                cx,
            ));
        }
        if row_matches("Trim Final Newlines", "Trims all new lines after the final content in a file when saving.", "files.trimFinalNewlines") {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-trim-final-newlines",
                "Trim Final Newlines",
                "Trims all new lines after the final content in a file when saving.",
                "files.trimFinalNewlines",
                modified_for("files.trimFinalNewlines"),
                s.trim_final_newlines,
                false,
                cx,
            ));
        }
        if row_matches("Insert Final Newline", "Ensures a file ends in a newline when saving.", "files.insertFinalNewline") {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-insert-final-newline",
                "Insert Final Newline",
                "Ensures a file ends in a newline when saving.",
                "files.insertFinalNewline",
                modified_for("files.insertFinalNewline"),
                s.insert_final_newline,
                false,
                cx,
            ));
        }
        if !rows.is_empty() {
            let mut cat = div().class("settings-category").child(
                div().class("settings-category-title").child("Files"),
            );
            for row in rows {
                cat = cat.child(row);
            }
            content = content.child(cat);
        }

        // ---- Terminal -----------------------------------------------------
        let mut rows: Vec<Div> = Vec::new();
        if row_matches("Terminal Shell", "The shell used by the integrated terminal.", "bucode.terminalShell") {
            let shell = s.terminal_shell.as_deref().unwrap_or("$SHELL").to_string();
            let modified = modified_for("bucode.terminalShell");
            let row = div()
                .id("settings-row-terminal-shell")
                .class(Self::setting_row_class(modified))
                .on_click(cx.listener(|this, _, _, cx| {
                    let value = this
                        .settings
                        .terminal_shell
                        .clone()
                        .unwrap_or_else(|| "$SHELL".to_string());
                    let cursor = value.chars().count();
                    this.overlay = Overlay::Input(super::InputState {
                        title: "Terminal Shell".to_string(),
                        value,
                        cursor,
                        anchor: None,
                        placeholder: "Type a shell command and press Enter".to_string(),
                        purpose: InputPurpose::TerminalShell,
                        password: false,
                        validation_message: None,
                    });
                    this.focus = FocusArea::Input;
                    cx.notify();
                }))
                .child(
                    div()
                        .class("setting-info")
                        .child(Self::setting_title("Terminal Shell", modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child("The shell used by the integrated terminal."),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                "bucode.terminalShell",
                modified,
                div().class("setting-input").child(shell),
                cx,
            )));
        }
        let default_profile_key = crate::model::settings::terminal_default_profile_setting_key();
        if row_matches(
            "Default Terminal Profile",
            "The default terminal profile used by the integrated terminal.",
            default_profile_key,
        ) {
            let modified = modified_for(default_profile_key);
            let label = s
                .terminal_default_profile
                .clone()
                .unwrap_or_else(|| "Default Shell".to_string());
            let row = div()
                .id("settings-row-terminal-default-profile")
                .class(Self::setting_row_class(modified))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_palette(PaletteMode::TerminalDefaultProfile);
                    cx.notify();
                }))
                .child(
                    div()
                        .class("setting-info")
                        .child(Self::setting_title("Default Terminal Profile", modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child("The default terminal profile used by the integrated terminal."),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                default_profile_key,
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(label))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        if !rows.is_empty() {
            let mut cat = div().class("settings-category").child(
                div().class("settings-category-title").child("Terminal"),
            );
            for row in rows {
                cat = cat.child(row);
            }
            content = content.child(cat);
        }

        // ---- Workspace files ---------------------------------------------
        if row_matches("Workspace Settings .bucode settings.json", "Open the workspace settings file in the editor.", "workspace settings") {
            let mut cat = div().class("settings-category").child(
                div().class("settings-category-title").child("Workspace"),
            );
            cat = cat.child(
                div()
                    .id("settings-row-workspace-file")
                    .class("setting-row")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.execute_command("preferences.open_workspace_settings", window, cx);
                    }))
                    .child(
                        div()
                            .class("setting-info")
                            .child(
                                div()
                                    .class("setting-title")
                                    .child("Workspace Settings (.bucode/settings.json)"),
                            )
                            .child(
                                div()
                                    .class("setting-desc")
                                    .child(if has_workspace {
                                        "Workspace-specific settings override user settings. Stored at <workspace>/.bucode/settings.json (after .vscode/settings.json)."
                                    } else {
                                        "Open a folder to edit workspace-specific settings."
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .class("setting-control")
                            .child(
                                div()
                                    .class("settings-link-btn")
                                    .child("Open JSON"),
                            ),
                    ),
            );
            content = content.child(cat);
        }

        page = page.child(content);
        page
    }

    /// Legacy sidebar hook (Settings now opens as an editor page).
    pub(super) fn render_settings_body(&mut self, _cx: &mut Context<Self>) -> Div {
        div()
            .class("sidebar-empty")
            .child("Settings opened in the editor.")
    }

    fn bool_setting_row(
        &self,
        scope: SettingsScope,
        language: Option<&str>,
        id: &'static str,
        label: &'static str,
        desc: &'static str,
        key: &'static str,
        modified: bool,
        value: bool,
        string_value: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let click_language = language.map(str::to_string);
        let row = div()
            .id(id)
            .class(Self::setting_row_class(modified))
            .on_click(cx.listener(move |this, _, _, cx| {
                // Read the live setting instead of the value captured at the
                // previous render so rapid clicks always toggle consistently.
                let current = match key {
                    "editor.wordWrap" => this.settings.word_wrap,
                    "editor.minimap.enabled" => this.settings.minimap,
                    "editor.lineNumbers" => this.settings.line_numbers,
                    "breadcrumbs.enabled" => this.settings.breadcrumbs,
                    "window.menuBarVisibility" => this.settings.menu_bar_visible(),
                    "workbench.activityBar.visible" => this.settings.activity_bar_visible,
                    "workbench.statusBar.visible" => this.settings.status_bar_visible,
                    "editor.formatOnSave" => this.settings.format_on_save,
                    "files.trimTrailingWhitespace" => this.settings.trim_trailing_whitespace,
                    "files.trimTrailingWhitespaceInRegexAndStrings" => {
                        this.settings.trim_trailing_whitespace_in_regex_and_strings
                    }
                    "files.trimFinalNewlines" => this.settings.trim_final_newlines,
                    "files.insertFinalNewline" => this.settings.insert_final_newline,
                    _ => value,
                };
                let current = click_language
                    .as_deref()
                    .and_then(|lang| this.settings.language_bool(lang, key))
                    .unwrap_or(current);
                let next = if key == "window.menuBarVisibility" {
                    json!(if current { "compact" } else { "classic" })
                } else if string_value {
                    json!(if current { "off" } else { "on" })
                } else {
                    json!(!current)
                };
                this.write_setting_target(scope, click_language.as_deref(), key, next, cx);
            }))
            .child(
                div()
                    .class("setting-info")
                    .child(Self::setting_title(label, modified))
                    .child(div().class("setting-desc").child(desc)),
            );
        row.child(self.setting_control(
            scope,
            language,
            key,
            modified,
            div()
                .class(if value {
                    "setting-switch on"
                } else {
                    "setting-switch"
                })
                .child(div().class("setting-switch-knob")),
            cx,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_matches_is_case_insensitive_and_checks_each_field() {
        assert!(setting_matches(
            "",
            "Word Wrap",
            "Controls how the editor wraps long lines.",
            "editor.wordWrap"
        ));
        let query = "  WORD wrap ".trim().to_lowercase();
        assert!(setting_matches(
            &query,
            "Word Wrap",
            "Controls how the editor wraps long lines.",
            "editor.wordWrap"
        ));
        assert!(setting_matches(
            "editor.wordwrap",
            "Word Wrap",
            "Controls how the editor wraps long lines.",
            "editor.wordWrap"
        ));
        assert!(setting_matches(
            "wraps long lines",
            "Word Wrap",
            "Controls how the editor wraps long lines.",
            "editor.wordWrap"
        ));
        assert!(!setting_matches(
            "minimap",
            "Word Wrap",
            "Controls how the editor wraps long lines.",
            "editor.wordWrap"
        ));
        let unicode = "Über".trim().to_lowercase();
        assert!(setting_matches(&unicode, "ÜBERSICHT", "", ""));
        assert!(setting_matches(&unicode, "über", "", ""));
        assert!(!setting_matches(&unicode, "other", "", ""));
    }

    #[test]
    fn setting_matches_handles_vscode_filter_tokens_and_terms() {
        // The Go extension links to `workbench.action.openSettings` with
        // `@lang:go onSave`; the language filter is dropped and the free term
        // matches the setting key.
        assert!(setting_matches(
            &"@lang:go onSave".to_lowercase(),
            "Format On Save",
            "Formats a file on save using the active language server.",
            "editor.formatOnSave"
        ));
        assert!(setting_matches(
            "@id:editor.formatonsave",
            "Format On Save",
            "Formats a file on save using the active language server.",
            "editor.formatOnSave"
        ));
        assert!(!setting_matches(
            "@id:editor.formatonsave",
            "Word Wrap",
            "Controls how the editor wraps long lines.",
            "editor.wordWrap"
        ));
        assert!(setting_matches(
            "wrap long",
            "Word Wrap",
            "Controls how the editor wraps long lines.",
            "editor.wordWrap"
        ));
        assert!(!setting_matches(
            "wrap minimap",
            "Word Wrap",
            "Controls how the editor wraps long lines.",
            "editor.wordWrap"
        ));
        // A query with only filters falls back to showing every setting.
        assert!(setting_matches("@modified", "Word Wrap", "", "editor.wordWrap"));
    }

    #[test]
    fn settings_query_parses_modified_lang_and_id_filters() {
        let parsed = parse_settings_query("@lang:go @modified onsave @id:format");
        assert_eq!(parsed.language.as_deref(), Some("go"));
        assert!(parsed.modified_only);
        assert_eq!(parsed.id.as_deref(), Some("format"));
        assert_eq!(parsed.terms, vec!["onsave"]);

        // @modified hides rows that are not modified in the selected scope.
        let modified = parse_settings_query("@modified");
        assert!(modified.matches("Word Wrap", "", "editor.wordWrap", true));
        assert!(!modified.matches("Word Wrap", "", "editor.wordWrap", false));

        // @lang: restricts rows to language-overridable settings.
        let lang = parse_settings_query("@lang:typescript");
        assert!(lang.matches("Word Wrap", "", "editor.wordWrap", false));
        assert!(!lang.matches(
            "Color Theme",
            "Sets the color theme.",
            "workbench.colorTheme",
            false
        ));

        assert_eq!(
            clear_language_filters("@lang:go onSave @lang:rust"),
            "onSave"
        );
    }

    #[test]
    fn open_settings_query_arg_accepts_string_and_object_queries() {
        assert_eq!(
            open_settings_query_arg(&[json!("@lang:go onSave")]),
            Some("@lang:go onSave".to_string())
        );
        assert_eq!(
            open_settings_query_arg(&[json!({ "query": "formatOnSave" })]),
            Some("formatOnSave".to_string())
        );
        assert_eq!(open_settings_query_arg(&[json!(42)]), None);
        assert_eq!(open_settings_query_arg(&[]), None);
        assert_eq!(open_settings_query_arg(&[json!("   ")]), None);
        let long = "q".repeat(MAX_SETTINGS_QUERY_CHARS + 50);
        assert_eq!(
            open_settings_query_arg(&[json!(long)])
                .unwrap()
                .chars()
                .count(),
            MAX_SETTINGS_QUERY_CHARS
        );
    }
}
