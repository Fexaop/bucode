//! VS Code-style Keyboard Shortcuts editor page: search, record, conflict
//! detection, reset to defaults, and JSON synchronization with
//! `<config>/User/keybindings.json`.

use std::collections::HashSet;

use blenderui::prelude::*;

use crate::model::commands::COMMANDS;
use crate::model::keymap::{
    Chord, Keybinding, normalize_key, remove_user_keybinding, write_user_keybinding,
};
use crate::model::settings::user_keybindings_path;

use super::icons;
use super::{FocusArea, Workbench};

/// Active key capture for the Keyboard Shortcuts editor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeybindingRecording {
    pub command: String,
    /// Preserves the `when` clause of the binding being edited.
    pub when: Option<String>,
    pub keys: Vec<Chord>,
}

#[derive(Clone, Debug)]
struct KeybindingRow {
    command: String,
    title: String,
    keybinding: String,
    when: Option<String>,
    source: &'static str,
    conflicts: Vec<String>,
    can_reset: bool,
    recording_keys: Option<String>,
}

fn format_sequence(keys: &[Chord]) -> String {
    keys.iter()
        .map(Chord::display)
        .collect::<Vec<_>>()
        .join(" ")
}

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

impl Workbench {
    pub fn open_keybindings_view(&mut self, cx: &mut Context<Self>) {
        self.collapse_split_for_global_view();
        self.settings_open = false;
        self.keybindings_open = true;
        self.active_webview = None;
        self.diff_editor = None;
        self.merge_editor = None;
        self.dismiss_search_editor();
        self.keybinding_recording = None;
        self.focus = FocusArea::Keybindings;
        cx.notify();
    }

    pub fn close_keybindings_view(&mut self, cx: &mut Context<Self>) {
        self.keybindings_open = false;
        self.keybinding_recording = None;
        if self.focus == FocusArea::Keybindings {
            self.focus = FocusArea::Editor;
        }
        cx.notify();
    }

    pub(super) fn keybindings_key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) {
        if self.keybinding_recording.is_some() {
            self.keybinding_record_key(e, cx);
            return;
        }
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        match key {
            "Escape" => {
                if !self.keybindings_query.is_empty() {
                    self.keybindings_query.clear();
                } else {
                    self.close_keybindings_view(cx);
                    return;
                }
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    super::delete_word_backward(&mut self.keybindings_query);
                } else {
                    self.keybindings_query.pop();
                }
            }
            "space" if !mods.control && !mods.alt => {
                self.keybindings_query.push(' ');
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            self.keybindings_query.push_str(ch);
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    pub(super) fn keybinding_record_key(
        &mut self,
        e: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        match key {
            "Escape" => {
                self.keybinding_recording = None;
                self.status_message = Some("Keybinding recording cancelled".into());
            }
            "Return" | "KP_Enter" if !mods.control && !mods.alt && !mods.shift => {
                let Some(recording) = self.keybinding_recording.take() else {
                    return;
                };
                if recording.keys.is_empty() {
                    self.keybinding_recording = Some(recording);
                    cx.notify();
                    return;
                }
                let key = format_sequence(&recording.keys);
                let path = user_keybindings_path(&self.config_dir);
                match write_user_keybinding(
                    &path,
                    &key,
                    &recording.command,
                    recording.when.as_deref(),
                ) {
                    Ok(()) => {
                        self.reload_user_keybindings();
                        self.status_message = Some(format!(
                            "Updated keybinding for {}: {key}",
                            recording.command
                        ));
                    }
                    Err(err) => {
                        self.status_message = Some(format!("Keybinding update failed: {err}"));
                    }
                }
            }
            "BackSpace" if self.keybinding_recording.as_ref().is_some_and(|r| !r.keys.is_empty()) => {
                if let Some(recording) = self.keybinding_recording.as_mut() {
                    recording.keys.pop();
                }
            }
            _ => {
                let normalized = normalize_key(key);
                if normalized.is_empty()
                    || matches!(
                        normalized.as_str(),
                        "control" | "ctrl" | "shift" | "alt" | "meta" | "super" | "win"
                    )
                {
                    return;
                }
                if let Some(recording) = self.keybinding_recording.as_mut() {
                    recording.keys.push(Chord {
                        key: normalized,
                        ctrl: mods.control,
                        shift: mods.shift,
                        alt: mods.alt,
                    });
                }
            }
        }
        cx.notify();
    }

    fn reload_user_keybindings(&mut self) {
        let (bindings, warnings) =
            Workbench::parse_user_keybindings(&user_keybindings_path(&self.config_dir));
        self.keymap_user_bindings = bindings;
        self.keymap_user_warnings = warnings;
        let key_warnings = self.rebuild_keymap();
        if !key_warnings.is_empty() {
            self.status_message = Some(format!("Config: {}", key_warnings.join("; ")));
        }
    }

    fn start_keybinding_recording(&mut self, command: String, cx: &mut Context<Self>) {
        let when = self
            .keymap
            .bindings()
            .iter()
            .find(|b| b.command == command)
            .and_then(|b| b.when.clone());
        self.keybinding_recording = Some(KeybindingRecording {
            command,
            when,
            keys: Vec::new(),
        });
        self.focus = FocusArea::Keybindings;
        cx.notify();
    }

    fn reset_keybinding(&mut self, command: &str, cx: &mut Context<Self>) {
        let path = user_keybindings_path(&self.config_dir);
        match remove_user_keybinding(&path, command) {
            Ok(()) => {
                if self
                    .keybinding_recording
                    .as_ref()
                    .is_some_and(|recording| recording.command == command)
                {
                    self.keybinding_recording = None;
                }
                self.reload_user_keybindings();
                self.status_message = Some(format!("Reset keybinding for {command}"));
            }
            Err(err) => {
                self.status_message = Some(format!("Keybinding reset failed: {err}"));
            }
        }
        cx.notify();
    }

    fn keybinding_command_title(&self, command: &str) -> String {
        if let Some(cmd) = COMMANDS.iter().find(|c| c.id == command) {
            return cmd.palette_label();
        }
        if let Some(cmd) = self.ext_commands.iter().find(|c| c.command == command) {
            let title = cmd.title.trim();
            let title = if title.is_empty() { command } else { title };
            return match cmd.category.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                Some(category) => format!("{category}: {title}"),
                None => title.to_string(),
            };
        }
        command.to_string()
    }

    fn keybinding_conflicts<'a>(
        &self,
        binding: &Keybinding,
        command: &str,
        all: &'a [Keybinding],
    ) -> Vec<String> {
        let mut conflicts = Vec::new();
        for other in all {
            if other.command == command || other.keys != binding.keys {
                continue;
            }
            let overlaps = match (binding.when.as_deref(), other.when.as_deref()) {
                (None, _) | (_, None) => true,
                (Some(a), Some(b)) => a.trim() == b.trim(),
            };
            if overlaps && !conflicts.contains(&other.command) {
                conflicts.push(other.command.clone());
            }
        }
        conflicts
    }

    fn keybinding_rows(&self, query: &str) -> Vec<KeybindingRow> {
        let query = query.trim().to_lowercase();
        let mut command_ids: Vec<String> = COMMANDS.iter().map(|c| c.id.to_string()).collect();
        let mut seen: HashSet<String> = command_ids.iter().cloned().collect();
        for cmd in &self.ext_commands {
            if !cmd.command.is_empty() && seen.insert(cmd.command.clone()) {
                command_ids.push(cmd.command.clone());
            }
        }
        for binding in self.keymap.bindings() {
            if seen.insert(binding.command.clone()) {
                command_ids.push(binding.command.clone());
            }
        }
        for user in &self.keymap_user_bindings {
            let id = user.command.trim().trim_start_matches('-');
            if !id.is_empty() && seen.insert(id.to_string()) {
                command_ids.push(id.to_string());
            }
        }

        let all_bindings = self.keymap.bindings();
        let mut rows = Vec::new();
        for command in command_ids {
            let title = self.keybinding_command_title(&command);
            let bindings: Vec<&Keybinding> = all_bindings
                .iter()
                .filter(|binding| binding.command == command)
                .collect();
            let keybinding = bindings
                .iter()
                .map(|binding| format_sequence(&binding.keys))
                .collect::<Vec<_>>()
                .join(", ");
            let mut when_parts: Vec<String> = Vec::new();
            for binding in &bindings {
                if let Some(when) = binding.when.as_deref().map(str::trim) {
                    if !when.is_empty() && !when_parts.iter().any(|existing| existing == when) {
                        when_parts.push(when.to_string());
                    }
                }
            }
            let when = (!when_parts.is_empty()).then(|| when_parts.join(", "));
            let removal = format!("-{command}");
            let has_user_override = self.keymap_user_bindings.iter().any(|user| {
                let entry = user.command.trim();
                entry == command || entry == removal
            });
            let has_extension_binding = self.extensions.iter().any(|ext| {
                ext.enabled
                    && ext.keybindings.iter().any(|binding| {
                        let entry = binding.command.trim();
                        entry == command || entry == removal
                    })
            });
            let source = if has_user_override {
                "User"
            } else if has_extension_binding {
                "Extension"
            } else {
                "Default"
            };
            let mut conflicts: Vec<String> = Vec::new();
            for binding in &bindings {
                for other in self.keybinding_conflicts(binding, &command, all_bindings) {
                    if !conflicts.contains(&other) {
                        conflicts.push(other);
                    }
                }
            }
            let conflict_titles: Vec<String> = conflicts
                .iter()
                .map(|other| self.keybinding_command_title(other))
                .collect();
            let recording_keys = self
                .keybinding_recording
                .as_ref()
                .filter(|recording| recording.command == command)
                .map(|recording| {
                    if recording.keys.is_empty() {
                        "Press keys...".to_string()
                    } else {
                        format_sequence(&recording.keys)
                    }
                });

            if !query.is_empty()
                && !contains_ignore_case(&title, &query)
                && !contains_ignore_case(&command, &query)
                && !contains_ignore_case(&keybinding, &query)
                && !contains_ignore_case(&source, &query)
                && !when
                    .as_deref()
                    .is_some_and(|value| contains_ignore_case(value, &query))
            {
                continue;
            }

            rows.push(KeybindingRow {
                command,
                title,
                keybinding,
                when,
                source,
                conflicts: conflict_titles,
                can_reset: has_user_override,
                recording_keys,
            });
        }
        rows
    }

    /// Full VS Code-like Keyboard Shortcuts page rendered in the editor area.
    pub(crate) fn render_keybindings_view(&mut self, cx: &mut Context<Self>) -> Div {
        let query = self.keybindings_query.trim().to_lowercase();
        let rows = self.keybinding_rows(&query);

        let mut search = span().class("settings-search");
        if self.keybindings_query.is_empty() {
            search = search
                .class("settings-search placeholder")
                .child("Type to search keybindings");
        } else {
            search = search.child(self.keybindings_query.clone());
        }
        if self.focus == FocusArea::Keybindings {
            search = search.child(span().class("caret").child(""));
        }
        let search_box = div()
            .id("keybindings-search")
            .class(if self.focus == FocusArea::Keybindings {
                "settings-search-box focus"
            } else {
                "settings-search-box"
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.focus = FocusArea::Keybindings;
                cx.notify();
            }))
            .child(icons::icon_class(icons::SEARCH, "settings-search-icon"))
            .child(search);

        let mut page = div().id("keybindings-page").class("settings-page keybindings-page");
        page = page.child(
            div()
                .class("settings-topbar")
                .child(div().class("settings-heading").child("Keyboard Shortcuts"))
                .child(
                    div()
                        .id("keybindings-open-json")
                        .class("settings-json-btn")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.execute_command("preferences.open_keybindings", window, cx);
                        }))
                        .child("Open Keyboard Shortcuts (JSON)"),
                ),
        );
        page = page.child(
            div()
                .class("settings-search-row")
                .child(search_box)
                .child(
                    div()
                        .class("settings-scope-hint keybindings-hint")
                        .child(format!("{} commands", rows.len())),
                ),
        );

        let mut list = div().id("keybindings-list").class("keybindings-list");
        if rows.is_empty() {
            list = list.child(
                div()
                    .class("keybindings-empty")
                    .child("No keybindings match your search."),
            );
        }
        for row in rows {
            let command = row.command.clone();
            let key_id = format!("keybindings-key-{}", row.command);
            let recording = row.recording_keys.is_some();
            let mut key_cell = div()
                .id(key_id)
                .class(if recording {
                    "keybinding-key recording"
                } else {
                    "keybinding-key"
                });
            if let Some(recording_keys) = row.recording_keys.clone() {
                key_cell = key_cell.child(recording_keys);
            } else if row.keybinding.is_empty() {
                key_cell = key_cell
                    .class("unassigned")
                    .child("Unassigned");
            } else {
                key_cell = key_cell.child(row.keybinding.clone());
            }
            let cmd_for_click = command.clone();
            let key_cell = key_cell.on_click(cx.listener(move |this, _, _, cx| {
                this.start_keybinding_recording(cmd_for_click.clone(), cx);
            }));

            let mut info = div()
                .class("keybinding-info")
                .child(div().class("keybinding-title").child(row.title.clone()))
                .child(div().class("keybinding-command").child(row.command.clone()));
            if let Some(when) = row.when.clone() {
                info = info.child(div().class("keybinding-when").child(format!("when: {when}")));
            }
            if !row.conflicts.is_empty() {
                info = info.child(
                    div()
                        .id(format!("keybindings-conflict-{}", row.command))
                        .class("keybinding-conflict")
                        .child(format!("Conflicts with: {}", row.conflicts.join(", "))),
                );
            }

            let mut controls = div().class("keybinding-controls").child(key_cell);
            if row.can_reset {
                let cmd_for_reset = command.clone();
                controls = controls.child(
                    div()
                        .id(format!("keybindings-reset-{}", row.command))
                        .class("keybinding-reset")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.reset_keybinding(&cmd_for_reset, cx);
                        }))
                        .child("Reset"),
                );
            }
            let row_div = div()
                .id(format!("keybindings-row-{}", command))
                .class("keybinding-row")
                .child(info)
                .child(
                    div()
                        .class("keybinding-meta")
                        .child(span().class("keybinding-source").child(row.source))
                        .child(controls),
                );
            list = list.child(row_div);
        }
        page = page.child(div().class("settings-content").child(list));

        if let Some(recording) = &self.keybinding_recording {
            page = page.child(
                div()
                    .id("keybindings-recording-banner")
                    .class("keybindings-recording-banner")
                    .child(format!(
                        "Recording shortcut for {} — press Enter to save, Backspace to remove a chord, Esc to cancel",
                        recording.command
                    )),
            );
        }
        page
    }
}
