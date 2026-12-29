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

/// `query` must already be trimmed and lowercased once per frame.
///
/// VS Code search filters (`@lang:go`, `@modified`, ...) are ignored because
/// bucode does not index language-override metadata yet; `@id:` narrows the
/// match to the setting key. Every remaining term must match one field.
fn setting_matches(query: &str, label: &str, desc: &str, key: &str) -> bool {
    for token in query.split_whitespace() {
        let term = if let Some(id) = token.strip_prefix("@id:") {
            id
        } else if token.starts_with('@') {
            continue;
        } else {
            token
        };
        if term.is_empty() {
            continue;
        }
        if !(contains_ignore_case(label, term)
            || contains_ignore_case(desc, term)
            || contains_ignore_case(key, term))
        {
            return false;
        }
    }
    true
}

impl Workbench {
    pub fn open_settings_view(&mut self, cx: &mut Context<Self>) {
        self.collapse_split_for_global_view();
        self.settings_open = true;
        self.active_webview = None;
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
        let result = match scope {
            SettingsScope::User => {
                write_user_setting(&self.config_dir, key, value)
            }
            SettingsScope::Workspace => {
                match self.workspace.root.as_deref() {
                    Some(root) => write_workspace_setting(root, key, value),
                    None => Err("Open a folder to edit workspace settings".to_string()),
                }
            }
        };
        match result {
            Ok(()) => {
                self.reload_config();
                self.status_message = Some(format!(
                    "Updated {} setting: {key}",
                    match scope {
                        SettingsScope::User => "user",
                        SettingsScope::Workspace => "workspace",
                    }
                ));
            }
            Err(err) => {
                self.status_message = Some(format!("Setting update failed: {err}"));
            }
        }
        cx.notify();
    }

    /// Full VS Code-like Settings page rendered in the editor area.
    pub(crate) fn render_settings_view(&mut self, cx: &mut Context<Self>) -> Div {
        let scope = self.settings_scope;
        let query = self.settings_query.trim().to_lowercase();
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
        page = page.child(
            div()
                .class("settings-search-row")
                .child(search_box)
                .child(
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
                ),
        );
        page = page.child(
            div()
                .class("settings-scope-hint")
                .child(format!(
                    "{} — {}",
                    match scope {
                        SettingsScope::User => "User settings",
                        SettingsScope::Workspace => "Workspace settings",
                    },
                    scope_path.display()
                )),
        );

        let mut content = div().id("settings-content").class("settings-content");

        // ---- Appearance ---------------------------------------------------
        let mut rows: Vec<Div> = Vec::new();
        if setting_matches(&query, "Color Theme", "Sets the color theme of the workbench.", "workbench.colorTheme") {
            rows.push(
                div()
                    .id("settings-row-color-theme")
                    .class("setting-row")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_palette(PaletteMode::ColorTheme);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .class("setting-info")
                            .child(div().class("setting-title").child("Color Theme"))
                            .child(
                                div()
                                    .class("setting-desc")
                                    .child("Specifies the color theme used in the workbench."),
                            ),
                    )
                    .child(
                        div()
                            .class("setting-control")
                            .child(
                                div()
                                    .class("setting-select")
                                    .child(span().class("setting-select-label").child(self.active_color_theme.label.clone()))
                                    .child(icons::icon(icons::CHEVRON_DOWN)),
                            ),
                    ),
            );
        }
        if setting_matches(&query, "File Icon Theme", "Specifies the file icon theme used in the workbench.", "workbench.iconTheme") {
            rows.push(
                div()
                    .id("settings-row-icon-theme")
                    .class("setting-row")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_palette(PaletteMode::IconTheme);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .class("setting-info")
                            .child(div().class("setting-title").child("File Icon Theme"))
                            .child(
                                div()
                                    .class("setting-desc")
                                    .child("Specifies the file icon theme used in the workbench."),
                            ),
                    )
                    .child(
                        div()
                            .class("setting-control")
                            .child(
                                div()
                                    .class("setting-select")
                                    .child(span().class("setting-select-label").child(self.active_icon_theme.label.clone()))
                                    .child(icons::icon(icons::CHEVRON_DOWN)),
                            ),
                    ),
            );
        }
        if setting_matches(
            &query,
            "Menu Bar Visibility",
            "Controls the visibility of the menu bar.",
            "window.menuBarVisibility",
        ) {
            rows.push(self.bool_setting_row(
                scope,
                "settings-row-menu-bar",
                "Menu Bar Visibility",
                "Controls the visibility of the menu bar.",
                "window.menuBarVisibility",
                s.menu_bar_visible(),
                false,
                cx,
            ));
        }
        if setting_matches(
            &query,
            "Activity Bar Visibility",
            "Controls whether the activity bar is visible.",
            "workbench.activityBar.visible",
        ) {
            rows.push(self.bool_setting_row(
                scope,
                "settings-row-activity-bar",
                "Activity Bar Visibility",
                "Controls whether the activity bar is visible.",
                "workbench.activityBar.visible",
                s.activity_bar_visible,
                false,
                cx,
            ));
        }
        if setting_matches(
            &query,
            "Status Bar Visibility",
            "Controls whether the status bar is visible.",
            "workbench.statusBar.visible",
        ) {
            rows.push(self.bool_setting_row(
                scope,
                "settings-row-status-bar",
                "Status Bar Visibility",
                "Controls whether the status bar is visible.",
                "workbench.statusBar.visible",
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
            if setting_matches(&query, label, desc, key) {
                rows.push(self.bool_setting_row(
                    scope,
                    id,
                    label,
                    desc,
                    key,
                    value,
                    string_value,
                    cx,
                ));
            }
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
        if setting_matches(&query, "Auto Save", "Controls auto save of editors that have unsaved changes.", "files.autoSave") {
            rows.push(
                div()
                    .id("settings-row-auto-save")
                    .class("setting-row")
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
                            .child(div().class("setting-title").child("Auto Save"))
                            .child(
                                div()
                                    .class("setting-desc")
                                    .child("Controls auto save of editors that have unsaved changes."),
                            ),
                    )
                    .child(
                        div()
                            .class("setting-control")
                            .child(
                                div()
                                    .class("setting-select")
                                    .child(span().class("setting-select-label").child(s.auto_save.clone()))
                                    .child(icons::icon(icons::CHEVRON_DOWN)),
                            ),
                    ),
            );
        }
        if setting_matches(&query, "Auto Save Delay", "Controls the delay in milliseconds after which an editor with unsaved changes is saved.", "files.autoSaveDelay") {
            let value = s.auto_save_delay_ms;
            rows.push(
                div()
                    .id("settings-row-auto-save-delay")
                    .class("setting-row")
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
                            .child(div().class("setting-title").child("Auto Save Delay"))
                            .child(
                                div()
                                    .class("setting-desc")
                                    .child("Controls the delay in milliseconds after which an editor with unsaved changes is saved."),
                            ),
                    )
                    .child(
                        div()
                            .class("setting-control")
                            .child(
                                div()
                                    .class("setting-select")
                                    .child(span().class("setting-select-label").child(format!("{value} ms")))
                                    .child(icons::icon(icons::CHEVRON_DOWN)),
                            ),
                    ),
            );
        }
        if setting_matches(&query, "Format On Save", "Formats a file on save using the active language server.", "editor.formatOnSave") {
            rows.push(self.bool_setting_row(
                scope,
                "settings-row-format-on-save",
                "Format On Save",
                "Formats a file on save using the active language server.",
                "editor.formatOnSave",
                s.format_on_save,
                false,
                cx,
            ));
        }
        if setting_matches(&query, "Trim Trailing Whitespace", "Trims trailing whitespace when saving a file.", "files.trimTrailingWhitespace") {
            rows.push(self.bool_setting_row(
                scope,
                "settings-row-trim-trailing-whitespace",
                "Trim Trailing Whitespace",
                "Trims trailing whitespace when saving a file.",
                "files.trimTrailingWhitespace",
                s.trim_trailing_whitespace,
                false,
                cx,
            ));
        }
        if setting_matches(&query, "Trim Trailing Whitespace In Regex And Strings", "Removes trailing whitespace from multiline strings and regexes on save or when running Trim Trailing Whitespace.", "files.trimTrailingWhitespaceInRegexAndStrings") {
            rows.push(self.bool_setting_row(
                scope,
                "settings-row-trim-trailing-whitespace-regex-strings",
                "Trim Trailing Whitespace In Regex And Strings",
                "Removes trailing whitespace from multiline strings and regexes on save or when running Trim Trailing Whitespace.",
                "files.trimTrailingWhitespaceInRegexAndStrings",
                s.trim_trailing_whitespace_in_regex_and_strings,
                false,
                cx,
            ));
        }
        if setting_matches(&query, "Trim Final Newlines", "Trims all new lines after the final content in a file when saving.", "files.trimFinalNewlines") {
            rows.push(self.bool_setting_row(
                scope,
                "settings-row-trim-final-newlines",
                "Trim Final Newlines",
                "Trims all new lines after the final content in a file when saving.",
                "files.trimFinalNewlines",
                s.trim_final_newlines,
                false,
                cx,
            ));
        }
        if setting_matches(&query, "Insert Final Newline", "Ensures a file ends in a newline when saving.", "files.insertFinalNewline") {
            rows.push(self.bool_setting_row(
                scope,
                "settings-row-insert-final-newline",
                "Insert Final Newline",
                "Ensures a file ends in a newline when saving.",
                "files.insertFinalNewline",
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
        if setting_matches(&query, "Terminal Shell", "The shell used by the integrated terminal.", "bucode.terminalShell") {
            let shell = s.terminal_shell.as_deref().unwrap_or("$SHELL").to_string();
            rows.push(
                div()
                    .id("settings-row-terminal-shell")
                    .class("setting-row")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let value = this
                            .settings
                            .terminal_shell
                            .clone()
                            .unwrap_or_else(|| "$SHELL".to_string());
                        this.overlay = Overlay::Input(super::InputState {
                            title: "Terminal Shell".to_string(),
                            value,
                            placeholder: "Type a shell command and press Enter".to_string(),
                            purpose: InputPurpose::TerminalShell,
                            password: false,
                        });
                        this.focus = FocusArea::Input;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .class("setting-info")
                            .child(div().class("setting-title").child("Terminal Shell"))
                            .child(
                                div()
                                    .class("setting-desc")
                                    .child("The shell used by the integrated terminal."),
                            ),
                    )
                    .child(
                        div()
                            .class("setting-control")
                            .child(div().class("setting-input").child(shell)),
                    ),
            );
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
        if setting_matches(&query, "Workspace Settings .bucode settings.json", "Open the workspace settings file in the editor.", "workspace settings") {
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
        id: &'static str,
        label: &'static str,
        desc: &'static str,
        key: &'static str,
        value: bool,
        string_value: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .id(id)
            .class("setting-row")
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
                let next = if key == "window.menuBarVisibility" {
                    json!(if current { "compact" } else { "classic" })
                } else if string_value {
                    json!(if current { "off" } else { "on" })
                } else {
                    json!(!current)
                };
                this.write_setting_in_scope(scope, key, next, cx);
            }))
            .child(
                div()
                    .class("setting-info")
                    .child(div().class("setting-title").child(label))
                    .child(div().class("setting-desc").child(desc)),
            )
            .child(
                div().class("setting-control").child(
                    div()
                        .class(if value {
                            "setting-switch on"
                        } else {
                            "setting-switch"
                        })
                        .child(div().class("setting-switch-knob")),
                ),
            )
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
