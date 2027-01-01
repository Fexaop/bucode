//! VS Code-style Settings editor page: search bar, User/Workspace scope tabs,
//! category sections and setting rows with switches/dropdown-like controls.

use blenderui::prelude::*;
use serde_json::{Value, json};

use crate::model::settings::{
    SettingCategory, SettingSpec, setting_spec, user_settings_path, workspace_settings_path,
    write_user_setting, write_workspace_setting,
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

/// Pseudo-row linking to the workspace settings JSON file. It is not a real
/// setting key but uses the same metadata filter path as catalog rows.
const WORKSPACE_SETTINGS_ROW: SettingSpec = SettingSpec {
    key: "workspace settings",
    label: "Workspace Settings (.bucode/settings.json)",
    description: "Open the workspace settings file in the editor.",
    category: SettingCategory::Workspace,
    extension: "bucode",
    feature: "workspace",
    tags: &["workspace", "settings"],
    language_overridable: false,
};

/// Parsed VS Code-style Settings search query.
#[derive(Debug, Default)]
struct SettingsQuery {
    id: Option<String>,
    modified_only: bool,
    language: Option<String>,
    extension: Option<String>,
    tags: Vec<String>,
    feature: Option<String>,
    terms: Vec<String>,
}

fn parse_settings_query(query: &str) -> SettingsQuery {
    let mut out = SettingsQuery::default();
    for raw in query.split_whitespace() {
        let token = raw.to_lowercase();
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
        } else if let Some(ext) = token.strip_prefix("@ext:") {
            if !ext.is_empty() {
                out.extension = Some(ext.to_string());
            }
        } else if let Some(tag) = token.strip_prefix("@tag:") {
            if !tag.is_empty() {
                out.tags.push(tag.to_string());
            }
        } else if let Some(feature) = token.strip_prefix("@feature:") {
            if !feature.is_empty() {
                out.feature = Some(feature.to_string());
            }
        } else if token.starts_with('@') {
            // Unknown filter tokens are ignored, matching VS Code's
            // forward-compatible search behavior.
        } else {
            out.terms.push(token);
        }
    }
    out
}

impl SettingsQuery {
    fn matches_spec(&self, spec: &SettingSpec, modified: bool) -> bool {
        if self.modified_only && !modified {
            return false;
        }
        if self.language.is_some() && !spec.language_overridable {
            return false;
        }
        if let Some(id) = &self.id {
            if !contains_ignore_case(spec.key, id) {
                return false;
            }
        }
        if let Some(extension) = &self.extension {
            if !contains_ignore_case(spec.extension, extension) {
                return false;
            }
        }
        if let Some(feature) = &self.feature {
            if !contains_ignore_case(spec.feature, feature) {
                return false;
            }
        }
        if !self.tags.iter().all(|tag| {
            spec.tags
                .iter()
                .any(|candidate| contains_ignore_case(candidate, tag))
        }) {
            return false;
        }
        let category = spec.category.label();
        self.terms.iter().all(|term| {
            contains_ignore_case(spec.label, term)
                || contains_ignore_case(spec.description, term)
                || contains_ignore_case(spec.key, term)
                || contains_ignore_case(category, term)
                || contains_ignore_case(spec.feature, term)
                || spec.tags.iter().any(|tag| contains_ignore_case(tag, term))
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
/// [`SettingsQuery::matches_spec`] with real scope state.
#[cfg(test)]
fn setting_matches(query: &str, key: &str) -> bool {
    let spec = setting_spec(key).expect("known setting key");
    parse_settings_query(query).matches_spec(spec, true)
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
        let spec = |key: &'static str| {
            setting_spec(key).expect("known setting metadata")
        };
        let row_matches = |spec: &SettingSpec| {
            parsed_query.matches_spec(spec, modified_for(spec.key))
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
        let meta = spec("workbench.colorTheme");
        if row_matches(meta) {
            let modified = modified_for(meta.key);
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
                        .child(Self::setting_title(meta.label, modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child(meta.description),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                meta.key,
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(self.active_color_theme.label.clone()))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        let meta = spec("workbench.iconTheme");
        if row_matches(meta) {
            let modified = modified_for(meta.key);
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
                        .child(Self::setting_title(meta.label, modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child(meta.description),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                meta.key,
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(self.active_icon_theme.label.clone()))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        let meta = spec("window.menuBarVisibility");
        if row_matches(meta) {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-menu-bar",
                meta.label,
                meta.description,
                meta.key,
                modified_for(meta.key),
                s.menu_bar_visible(),
                false,
                cx,
            ));
        }
        let meta = spec("workbench.activityBar.visible");
        if row_matches(meta) {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-activity-bar",
                meta.label,
                meta.description,
                meta.key,
                modified_for(meta.key),
                s.activity_bar_visible,
                false,
                cx,
            ));
        }
        let meta = spec("workbench.statusBar.visible");
        if row_matches(meta) {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-status-bar",
                meta.label,
                meta.description,
                meta.key,
                modified_for(meta.key),
                s.status_bar_visible,
                false,
                cx,
            ));
        }
        if !rows.is_empty() {
            let mut cat = div().class("settings-category").child(
                div()
                    .class("settings-category-title")
                    .child(SettingCategory::Appearance.label()),
            );
            for row in rows {
                cat = cat.child(row);
            }
            content = content.child(cat);
        }

        // ---- Editor -------------------------------------------------------
        let mut rows: Vec<Div> = Vec::new();
        for (id, key, value, string_value) in [
            ("settings-row-word-wrap", "editor.wordWrap", s.word_wrap, true),
            ("settings-row-minimap", "editor.minimap.enabled", s.minimap, false),
            ("settings-row-line-numbers", "editor.lineNumbers", s.line_numbers, true),
            ("settings-row-breadcrumbs", "breadcrumbs.enabled", s.breadcrumbs, false),
        ] {
            let meta = spec(key);
            if row_matches(meta) {
                rows.push(self.bool_setting_row(
                    scope,
                    language.as_deref(),
                    id,
                    meta.label,
                    meta.description,
                    meta.key,
                    modified_for(meta.key),
                    value,
                    string_value,
                    cx,
                ));
            }
        }
        if !rows.is_empty() {
            let mut cat = div().class("settings-category").child(
                div()
                    .class("settings-category-title")
                    .child(SettingCategory::Editor.label()),
            );
            for row in rows {
                cat = cat.child(row);
            }
            content = content.child(cat);
        }

        // ---- Files --------------------------------------------------------
        let mut rows: Vec<Div> = Vec::new();
        let meta = spec("files.autoSave");
        if row_matches(meta) {
            let modified = modified_for(meta.key);
            let row = div()
                .id("settings-row-auto-save")
                .class(Self::setting_row_class(modified))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let next = match this.settings.auto_save.as_str() {
                        "off" => "afterDelay",
                        "afterDelay" => "onFocusChange",
                        _ => "off",
                    };
                    this.write_setting_in_scope(scope, meta.key, json!(next), cx);
                }))
                .child(
                    div()
                        .class("setting-info")
                        .child(Self::setting_title(meta.label, modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child(meta.description),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                meta.key,
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(s.auto_save.clone()))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        let meta = spec("files.autoSaveDelay");
        if row_matches(meta) {
            let value = s.auto_save_delay_ms;
            let modified = modified_for(meta.key);
            let row = div()
                .id("settings-row-auto-save-delay")
                .class(Self::setting_row_class(modified))
                .on_click(cx.listener(move |this, _, _, cx| {
                    const STEPS: [u64; 5] = [250, 500, 1000, 2000, 5000];
                    let current = this.settings.auto_save_delay_ms;
                    let idx = STEPS.iter().position(|v| *v == current).unwrap_or(2);
                    let next = STEPS[(idx + 1) % STEPS.len()];
                    this.write_setting_in_scope(scope, meta.key, json!(next), cx);
                }))
                .child(
                    div()
                        .class("setting-info")
                        .child(Self::setting_title(meta.label, modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child(meta.description),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                meta.key,
                modified,
                div()
                    .class("setting-select")
                    .child(span().class("setting-select-label").child(format!("{value} ms")))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
                cx,
            )));
        }
        let meta = spec("editor.formatOnSave");
        if row_matches(meta) {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-format-on-save",
                meta.label,
                meta.description,
                meta.key,
                modified_for(meta.key),
                s.format_on_save,
                false,
                cx,
            ));
        }
        let meta = spec("files.trimTrailingWhitespace");
        if row_matches(meta) {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-trim-trailing-whitespace",
                meta.label,
                meta.description,
                meta.key,
                modified_for(meta.key),
                s.trim_trailing_whitespace,
                false,
                cx,
            ));
        }
        let meta = spec("files.trimTrailingWhitespaceInRegexAndStrings");
        if row_matches(meta) {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-trim-trailing-whitespace-regex-strings",
                meta.label,
                meta.description,
                meta.key,
                modified_for(meta.key),
                s.trim_trailing_whitespace_in_regex_and_strings,
                false,
                cx,
            ));
        }
        let meta = spec("files.trimFinalNewlines");
        if row_matches(meta) {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-trim-final-newlines",
                meta.label,
                meta.description,
                meta.key,
                modified_for(meta.key),
                s.trim_final_newlines,
                false,
                cx,
            ));
        }
        let meta = spec("files.insertFinalNewline");
        if row_matches(meta) {
            rows.push(self.bool_setting_row(
                scope,
                language.as_deref(),
                "settings-row-insert-final-newline",
                meta.label,
                meta.description,
                meta.key,
                modified_for(meta.key),
                s.insert_final_newline,
                false,
                cx,
            ));
        }
        if !rows.is_empty() {
            let mut cat = div().class("settings-category").child(
                div()
                    .class("settings-category-title")
                    .child(SettingCategory::Files.label()),
            );
            for row in rows {
                cat = cat.child(row);
            }
            content = content.child(cat);
        }

        // ---- Terminal -----------------------------------------------------
        let mut rows: Vec<Div> = Vec::new();
        let meta = spec("bucode.terminalShell");
        if row_matches(meta) {
            let shell = s.terminal_shell.as_deref().unwrap_or("$SHELL").to_string();
            let modified = modified_for(meta.key);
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
                        .child(Self::setting_title(meta.label, modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child(meta.description),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                meta.key,
                modified,
                div().class("setting-input").child(shell),
                cx,
            )));
        }
        let default_profile_key = crate::model::settings::terminal_default_profile_setting_key();
        let meta = spec(default_profile_key);
        if row_matches(meta) {
            let modified = modified_for(meta.key);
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
                        .child(Self::setting_title(meta.label, modified))
                        .child(
                            div()
                                .class("setting-desc")
                                .child(meta.description),
                        ),
                );
            rows.push(row.child(self.setting_control(
                scope,
                language.as_deref(),
                meta.key,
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
                div()
                    .class("settings-category-title")
                    .child(SettingCategory::Terminal.label()),
            );
            for row in rows {
                cat = cat.child(row);
            }
            content = content.child(cat);
        }

        // ---- Workspace files ---------------------------------------------
        if row_matches(&WORKSPACE_SETTINGS_ROW) {
            let mut cat = div().class("settings-category").child(
                div()
                    .class("settings-category-title")
                    .child(SettingCategory::Workspace.label()),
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
                                    .child(WORKSPACE_SETTINGS_ROW.label),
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
        assert!(setting_matches("", "editor.wordWrap"));
        let query = "  WORD wrap ".trim().to_lowercase();
        assert!(setting_matches(&query, "editor.wordWrap"));
        assert!(setting_matches("editor.wordwrap", "editor.wordWrap"));
        assert!(setting_matches("wraps long lines", "editor.wordWrap"));
        assert!(setting_matches("editor", "editor.wordWrap"));
        assert!(!setting_matches("minimap", "editor.wordWrap"));
        let unicode = "Über".trim().to_lowercase();
        assert!(contains_ignore_case("ÜBERSICHT", &unicode));
        assert!(contains_ignore_case("über", &unicode));
        assert!(!contains_ignore_case("other", &unicode));
    }

    #[test]
    fn setting_matches_handles_vscode_filter_tokens_and_terms() {
        // The Go extension links to `workbench.action.openSettings` with
        // `@lang:go onSave`; the language filter restricts rows to
        // language-overridable settings and the free term matches the key.
        assert!(setting_matches("@lang:go onSave", "editor.formatOnSave"));
        assert!(!setting_matches("@lang:go", "workbench.colorTheme"));
        assert!(setting_matches("@id:editor.formatonsave", "editor.formatOnSave"));
        assert!(!setting_matches("@id:editor.formatonsave", "editor.wordWrap"));
        assert!(setting_matches("wrap long", "editor.wordWrap"));
        assert!(!setting_matches("wrap minimap", "editor.wordWrap"));
        // A query with only filters falls back to showing every setting.
        assert!(setting_matches("@modified", "editor.wordWrap"));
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
        let wrap = setting_spec("editor.wordWrap").unwrap();
        assert!(modified.matches_spec(wrap, true));
        assert!(!modified.matches_spec(wrap, false));

        // @lang: restricts rows to language-overridable catalog metadata.
        let lang = parse_settings_query("@lang:typescript");
        let theme = setting_spec("workbench.colorTheme").unwrap();
        assert!(lang.matches_spec(wrap, false));
        assert!(!lang.matches_spec(theme, false));

        assert_eq!(
            clear_language_filters("@lang:go onSave @lang:rust"),
            "onSave"
        );
    }

    #[test]
    fn settings_query_parses_metadata_filters() {
        let parsed = parse_settings_query("@EXT:Bucode @TAG:terminal @feature:term");
        assert_eq!(parsed.extension.as_deref(), Some("bucode"));
        assert_eq!(parsed.tags, vec!["terminal"]);
        assert_eq!(parsed.feature.as_deref(), Some("term"));

        let terminal = setting_spec("bucode.terminalShell").unwrap();
        let theme = setting_spec("workbench.colorTheme").unwrap();
        let ext = parse_settings_query("@ext:bucode");
        assert!(ext.matches_spec(terminal, false));
        assert!(!ext.matches_spec(theme, false));

        let tag = parse_settings_query("@tag:theme");
        assert!(tag.matches_spec(theme, false));
        assert!(!tag.matches_spec(terminal, false));

        let feature = parse_settings_query("@feature:themes");
        assert!(feature.matches_spec(theme, false));
        assert!(!feature.matches_spec(terminal, false));

        // Combined filters are ANDed with free terms; case-insensitive and
        // unicode terms still match metadata.
        assert!(setting_matches(
            "@ext:VSCode @tag:editor @feature:editor wrap",
            "editor.wordWrap"
        ));
        assert!(!setting_matches(
            "@ext:bucode @feature:editor wrap",
            "editor.wordWrap"
        ));
        assert!(setting_matches("@id:editor.wordwrap", "editor.wordWrap"));
        assert!(!setting_matches("@id:language", "editor.formatOnSave"));
        // Unknown @ filters are ignored rather than hiding all rows.
        assert!(setting_matches("@unknown:value wrap", "editor.wordWrap"));
        assert!(setting_matches("@tag:", "editor.wordWrap"));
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
