//! Workbench side of the Bun extension host: lifecycle, document/active-editor
//! sync, command palette contributions, status bar items, applying extension
//! edits, and the Extensions sidebar view.

use std::path::Path;
use std::sync::Arc;

use blenderui::prelude::*;

use crate::model::document::{Position, char_col_from_utf16};
use crate::services::lsp::Diagnostic;
use crate::services::exthost::{
    ActiveEditorSnapshot, ExtEdit, ExtHostEvent, ExtHostEventCallback, ExtensionHost,
    ExtensionHostOptions,
};

use super::Workbench;

impl Workbench {
    pub(super) fn reset_exthost_for_workspace(&mut self) {
        if let Some(host) = &self.exthost {
            host.shutdown();
        }
        self.exthost = None;
        self.exthost_root = None;
        self.exthost_ready = false;
        self.extensions.clear();
        self.ext_commands.clear();
        self.ext_status_items.clear();
        self.ext_open_docs.clear();
        self.ext_active = None;
        self.ext_provider_pending.clear();
        self.clear_ext_prompts();
        self.extension_color_themes.clear();
        self.extension_icon_themes.clear();
        self.preview_color_theme = None;
        self.preview_icon_theme = None;
        self.extension_state =
            crate::model::extension_state::ExtensionState::load(
                &self.config_dir,
                self.workspace.root.as_deref(),
            );
        self.apply_theme_state();
    }

    /// Start the Bun extension host once per workspace when an extensions
    /// directory with at least one extension folder exists.
    pub(super) fn ensure_exthost(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.root.clone() else {
            return;
        };
        if self.exthost_root.as_deref() == Some(root.as_path()) {
            return;
        }
        self.exthost_root = Some(root.clone());
        if let Some(host) = self.exthost.take() {
            host.shutdown();
        }
        self.exthost_ready = false;
        self.extensions.clear();
        self.ext_commands.clear();
        self.ext_status_items.clear();
        self.ext_open_docs.clear();
        self.ext_active = None;
        self.ext_provider_pending.clear();
        self.clear_ext_prompts();
        self.extension_color_themes.clear();
        self.extension_icon_themes.clear();
        self.apply_theme_state();

        let mut candidates = vec![
            self.config_dir.join("extensions"),
            root.join(".bucode").join("extensions"),
            root.join(".vscode").join("extensions"),
        ];
        for dir in crate::services::exthost::vscode_extensions_dirs() {
            if !candidates.contains(&dir) {
                candidates.push(dir);
            }
        }
        let has_extension = candidates.iter().any(|dir| {
            dir.is_dir()
                && std::fs::read_dir(dir)
                    .map(|it| it.flatten().any(|e| e.path().is_dir()))
                    .unwrap_or(false)
        });
        if !has_extension {
            return;
        }
        let settings = crate::model::settings::raw_settings(&self.config_dir, Some(&root));
        let options = ExtensionHostOptions::default()
            .with_extensions_dirs(candidates)
            .with_workspace_root(root)
            .with_settings(settings)
            .with_disabled_extensions(self.extension_state.effective_disabled_ids());
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let callback: ExtHostEventCallback = Arc::new(move |event| {
            let sender = sender.clone();
            sender.send(move |app| {
                weak.update(app, |wb, cx| {
                    wb.on_exthost_event(event);
                    cx.notify();
                });
            });
        });
        match ExtensionHost::start(options, callback) {
            Ok(host) => {
                self.exthost = Some(host);
            }
            Err(e) => {
                self.push_output(format!("Extension host failed: {e}"));
                self.status_message = Some(format!("Extension host failed: {e}"));
            }
        }
    }

    pub(super) fn on_exthost_event(&mut self, event: ExtHostEvent) {
        match event {
            ExtHostEvent::Ready {
                extensions,
                commands,
            } => {
                self.extensions = extensions;
                self.ext_commands = commands
                    .into_iter()
                    .filter(|cmd| {
                        cmd.extension
                            .as_deref()
                            .map(|ext_id| {
                                self.extensions
                                    .iter()
                                    .find(|e| e.id == ext_id)
                                    .map(|e| e.enabled)
                                    .unwrap_or(true)
                            })
                            .unwrap_or(true)
                    })
                    .collect();
                self.exthost_ready = true;
                self.status_message = Some(format!(
                    "Extension host ready: {} extension(s), {} command(s)",
                    self.extensions.len(),
                    self.ext_commands.len()
                ));
                self.push_output(format!(
                    "extension host ready: {} extension(s), {} command(s)",
                    self.extensions.len(),
                    self.ext_commands.len()
                ));
                self.ext_open_docs.clear();
                self.ext_active = None;
                self.load_extension_themes();
                self.sync_exthost_documents();
            }
            ExtHostEvent::Log { message } => {
                self.push_output(format!("[extension host] {message}"));
            }
            ExtHostEvent::Message { level, text } => {
                self.status_message = Some(format!("{level}: {text}"));
                self.push_output(format!("[{level}] {text}"));
            }
            ExtHostEvent::StatusBar {
                id,
                text,
                tooltip,
                command,
                visible,
            } => {
                if visible {
                    self.ext_status_items.insert(
                        id,
                        super::ExtStatusItem {
                            text,
                            tooltip,
                            command,
                            visible,
                        },
                    );
                } else {
                    self.ext_status_items.remove(&id);
                }
            }
            ExtHostEvent::ApplyEdits {
                request_id,
                path,
                edits,
            } => {
                let ok = self.apply_extension_edits(&path, &edits);
                if let Some(host) = &self.exthost {
                    host.ack_edit(request_id, ok);
                }
                if ok {
                    self.ensure_cursor_visible();
                    self.status_message = Some(format!(
                        "Extension edited {}",
                        path.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string())
                    ));
                }
            }
            ExtHostEvent::CommandResult {
                request_id,
                ok,
                error,
            } => {
                let _ = request_id;
                if !ok {
                    let msg = error.unwrap_or_else(|| "unknown error".into());
                    self.status_message = Some(format!("Extension command failed: {msg}"));
                    self.push_output(format!("[extension] command failed: {msg}"));
                }
            }
            ExtHostEvent::Output { channel, text } => {
                self.push_output(format!("[{channel}] {}", text.trim_end()));
            }
            ExtHostEvent::Diagnostics { path, diagnostics } => {
                let key = Self::diag_key(&path);
                if diagnostics.is_empty() {
                    self.diagnostics.remove(&key);
                } else {
                    let converted = diagnostics
                        .into_iter()
                        .map(|d| Diagnostic {
                            range: crate::services::lsp::LspRange {
                                start: crate::services::lsp::LspPosition {
                                    line: d.start.line,
                                    character: d.start.character,
                                },
                                end: crate::services::lsp::LspPosition {
                                    line: d.end.line,
                                    character: d.end.character,
                                },
                            },
                            severity: Some(d.severity.saturating_add(1).clamp(1, 4)),
                            code: d.code.map(serde_json::Value::String),
                            source: d.source,
                            message: d.message,
                            tags: None,
                        })
                        .collect();
                    self.diagnostics.insert(key, converted);
                }
            }
            ExtHostEvent::SettingUpdate { key, value, target } => {
                if !key.is_empty() {
                    let workspace_target = matches!(target, Some(2) | Some(3));
                    let result = if workspace_target {
                        self.workspace
                            .root
                            .as_ref()
                            .ok_or_else(|| "no workspace open".to_string())
                            .and_then(|root| {
                                crate::model::settings::write_workspace_setting(root, &key, value)
                            })
                    } else {
                        crate::model::settings::write_user_setting(&self.config_dir, &key, value)
                    };
                    if let Err(err) = result {
                        self.push_output(format!("Extension setting update '{key}' failed: {err}"));
                    } else {
                        self.reload_config();
                        self.status_message = Some(format!(
                            "Setting updated{}: {key}",
                            if workspace_target { " (workspace)" } else { "" }
                        ));
                    }
                }
            }
            ExtHostEvent::OpenDocument { path } => {
                let root = self.workspace.root.clone();
                let target = if path.is_absolute() {
                    path
                } else if let Some(root) = root {
                    root.join(path)
                } else {
                    path
                };
                if target.is_file() {
                    self.load_file(&target);
                    self.status_message = Some(format!(
                        "Opened {}",
                        target
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| target.display().to_string())
                    ));
                } else {
                    self.status_message =
                        Some(format!("Cannot open {}: file not found", target.display()));
                }
            }
            ExtHostEvent::ProviderResult {
                request_id,
                kind: _,
                handled,
                result,
            } => {
                self.on_ext_provider_result(request_id, handled, result);
            }
            ExtHostEvent::ShowQuickPick {
                request_id,
                items,
                title,
                placeholder,
                can_pick_many,
            } => {
                self.enqueue_ext_prompt(super::ExtPrompt::QuickPick(
                    super::ExtQuickPickState::new(
                        request_id,
                        items,
                        title,
                        placeholder,
                        can_pick_many,
                    ),
                ));
            }
            ExtHostEvent::ShowInputBox {
                request_id,
                title,
                prompt,
                placeholder,
                value,
                password,
            } => {
                self.enqueue_ext_prompt(super::ExtPrompt::InputBox(super::ExtInputBoxState {
                    request_id,
                    title,
                    prompt,
                    placeholder,
                    value,
                    password,
                }));
            }
            ExtHostEvent::Exited { code } => {
                self.exthost = None;
                self.exthost_ready = false;
                self.extensions.clear();
                self.ext_commands.clear();
                self.ext_status_items.clear();
                self.ext_open_docs.clear();
                self.ext_active = None;
                self.ext_provider_pending.clear();
                self.clear_ext_prompts();
                self.extension_color_themes.clear();
                self.extension_icon_themes.clear();
                self.apply_theme_state();
                self.push_output(format!("extension host exited ({code:?})"));
            }
        }
    }

    /// Drop queued/running extension prompts (host reset or exit). The
    /// extension-side promise simply stays unresolved when the host is gone.
    fn clear_ext_prompts(&mut self) {
        self.ext_prompt_queue.clear();
        if matches!(
            self.overlay,
            super::Overlay::ExtQuickPick(_) | super::Overlay::ExtInputBox(_)
        ) {
            self.overlay = super::Overlay::None;
            self.focus = super::FocusArea::Editor;
        }
    }

    pub(super) fn show_ext_prompt(&mut self, prompt: super::ExtPrompt) {
        match prompt {
            super::ExtPrompt::QuickPick(state) => {
                self.overlay = super::Overlay::ExtQuickPick(state);
                self.focus = super::FocusArea::Palette;
            }
            super::ExtPrompt::InputBox(state) => {
                self.overlay = super::Overlay::ExtInputBox(state);
                self.focus = super::FocusArea::Input;
            }
        }
    }

    fn enqueue_ext_prompt(&mut self, prompt: super::ExtPrompt) {
        if matches!(self.overlay, super::Overlay::None) {
            self.show_ext_prompt(prompt);
        } else {
            self.ext_prompt_queue.push_back(prompt);
        }
    }

    /// Resolve the currently shown extension prompt with `value` (`null`
    /// cancels) and show the next queued prompt, if any.
    pub(super) fn finish_ext_prompt(&mut self, value: serde_json::Value) {
        let request_id = match &self.overlay {
            super::Overlay::ExtQuickPick(state) => state.request_id,
            super::Overlay::ExtInputBox(state) => state.request_id,
            _ => return,
        };
        self.overlay = super::Overlay::None;
        if let Some(host) = &self.exthost {
            host.respond_prompt(request_id, value);
        }
        self.focus = super::FocusArea::Editor;
        if let Some(next) = self.ext_prompt_queue.pop_front() {
            self.show_ext_prompt(next);
        }
    }

    /// Send `didOpen`/`didChange` for changed documents and refresh the active
    /// editor snapshot. Cheap when nothing changed (the common per-frame case).
    pub(super) fn sync_exthost_documents(&mut self) {
        if !self.exthost_ready {
            return;
        }
        let Some(host) = self.exthost.clone() else {
            return;
        };
        for open in &self.docs {
            let Some(path) = open.doc.path.clone() else {
                continue;
            };
            let version = open.doc.version;
            if self.ext_open_docs.get(&path) == Some(&version) {
                continue;
            }
            let lang = open
                .doc
                .language
                .lsp_id()
                .unwrap_or("plaintext")
                .to_string();
            let text = open.doc.text();
            let ver = version as i64;
            if self.ext_open_docs.contains_key(&path) {
                host.did_change(path.clone(), text, ver);
            } else {
                host.did_open(path.clone(), lang, text, ver);
            }
            self.ext_open_docs.insert(path, version);
        }
        let snapshot = self.active.and_then(|idx| {
            let open = self.docs.get(idx)?;
            let path = open.doc.path.clone()?;
            Some((
                path,
                open.doc
                    .language
                    .lsp_id()
                    .unwrap_or("plaintext")
                    .to_string(),
                open.doc.text(),
                open.doc.version,
            ))
        });
        match snapshot {
            Some((path, lang, text, version)) => {
                if self.ext_active.as_ref() != Some(&(path.clone(), version)) {
                    host.set_active_editor(Some(
                        ActiveEditorSnapshot::new(path.clone(), lang, text)
                            .with_version(version as i64),
                    ));
                    self.ext_active = Some((path, version));
                }
            }
            None => {
                if self.ext_active.take().is_some() {
                    host.set_active_editor(None);
                }
            }
        }
    }

    pub(super) fn exthost_did_save(&self, path: &Path) {
        if !self.exthost_ready {
            return;
        }
        if let Some(host) = &self.exthost {
            host.did_save(path.to_path_buf());
        }
    }

    pub(super) fn run_extension_command(&mut self, command: &str, cx: &mut Context<Self>) {
        self.run_extension_command_with_args(command, Vec::new(), cx);
    }

    pub(super) fn run_extension_command_with_args(
        &mut self,
        command: &str,
        args: Vec<serde_json::Value>,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.exthost.clone() else {
            self.status_message = Some("Extension host is not running".into());
            return;
        };
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        if host.execute_command_with_args(command, args, request_id) {
            self.status_message = Some(format!("Running extension command: {command}"));
        } else {
            self.status_message = Some("Extension host is not running".into());
        }
        cx.notify();
    }

    fn apply_extension_edits(&mut self, path: &Path, edits: &[ExtEdit]) -> bool {
        let key = Self::diag_key(path);
        let Some(idx) = self.docs.iter().position(|o| {
            o.doc
                .path
                .as_ref()
                .is_some_and(|p| Self::diag_key(p) == key)
        }) else {
            return false;
        };
        let line_count = self.docs[idx].doc.line_count();
        let mut converted: Vec<(Position, Position, String)> = Vec::with_capacity(edits.len());
        {
            let doc = &self.docs[idx].doc;
            for edit in edits {
                let sl = (edit.start.line as usize).min(line_count.saturating_sub(1));
                let el = (edit.end.line as usize).min(line_count.saturating_sub(1));
                let start_line = doc.line(sl).into_owned();
                let end_line = doc.line(el).into_owned();
                let sc = char_col_from_utf16(&start_line, edit.start.character);
                let ec = char_col_from_utf16(&end_line, edit.end.character);
                converted.push((
                    Position::new(sl, sc),
                    Position::new(el, ec),
                    edit.text.clone(),
                ));
            }
        }
        converted.sort_by(|a, b| b.0.cmp(&a.0));
        for (start, end, text) in converted {
            self.docs[idx].doc.apply_edit(start, end, &text);
        }
        true
    }

    fn toggle_extension_global(&mut self, id: &str, cx: &mut Context<Self>) {
        self.ext_menu = None;
        self.extension_state.toggle_global(id);
        if let Err(err) = self.extension_state.save_global(&self.config_dir) {
            self.status_message = Some(format!("Cannot save extension state: {err}"));
            return;
        }
        if let Some(root) = self.workspace.root.clone() {
            let _ = self.extension_state.save_workspace(&root);
        }
        let state = if self.extension_state.is_disabled(id) {
            "disabled globally"
        } else {
            "enabled globally"
        };
        self.status_message = Some(format!("{id}: {state}"));
        self.reset_exthost_for_workspace();
        cx.notify();
    }

    fn toggle_extension_workspace(&mut self, id: &str, cx: &mut Context<Self>) {
        self.ext_menu = None;
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Open a folder to use workspace extension overrides".into());
            return;
        };
        self.extension_state.toggle_workspace(id);
        if let Err(err) = self.extension_state.save_workspace(&root) {
            self.status_message = Some(format!("Cannot save extension state: {err}"));
            return;
        }
        let state = if self.extension_state.is_disabled(id) {
            "disabled for workspace"
        } else {
            "enabled for workspace"
        };
        self.status_message = Some(format!("{id}: {state}"));
        self.reset_exthost_for_workspace();
        cx.notify();
    }

    pub(super) fn render_extensions_body(&mut self, cx: &mut Context<Self>) -> Div {
        let mut body = div().id("extensions-scroll").class("sidebar-body");
        if self.exthost.is_none() {
            return body.child(
                div()
                    .class("placeholder-panel")
                    .child("No extension host is running for this folder.")
                    .child(
                        div()
                            .class("ext-path-hint")
                            .child(format!(
                                "Add VS Code-style extensions under {} or <folder>/.bucode/extensions.",
                                self.config_dir.join("extensions").display()
                            )),
                    ),
            );
        }
        if self.extensions.is_empty() {
            return body.child(
                div()
                    .class("placeholder-panel")
                    .child("No extensions installed."),
            );
        }
        let extensions = self.extensions.clone();
        let disabled_count = extensions
            .iter()
            .filter(|ext| self.extension_state.is_disabled(&ext.id))
            .count();
        body = body.child(
            div()
                .class("section-header")
                .child(if disabled_count > 0 {
                    format!(
                        "INSTALLED ({}) · {} DISABLED",
                        extensions.len(),
                        disabled_count
                    )
                } else {
                    format!("INSTALLED ({})", extensions.len())
                }),
        );
        for (i, ext) in extensions.iter().enumerate() {
            let display_name = if ext.display_name.is_empty() {
                ext.name.clone()
            } else {
                ext.display_name.clone()
            };
            let enabled = !self.extension_state.is_disabled(&ext.id);
            let globally_disabled = self.extension_state.is_globally_disabled(&ext.id);
            let workspace_overridden = self.extension_state.is_workspace_overridden(&ext.id);
            let menu_open = self.ext_menu.as_deref() == Some(ext.id.as_str());
            let mut item = div().class("ext-item");
            let icon_el = if let Some(icon_path) = ext.icon.as_ref().filter(|p| p.exists()) {
                div()
                    .class("ext-icon ext-icon-image")
                    .child(img().src(icon_path.to_string_lossy().into_owned()))
            } else {
                let letter = display_name
                    .chars()
                    .find(|c| c.is_alphanumeric())
                    .map(|c| c.to_ascii_uppercase().to_string())
                    .unwrap_or_else(|| "E".to_string());
                let palette = ["#3b82f6", "#8b5cf6", "#ec4899", "#ef4444", "#f59e0b", "#10b981", "#06b6d4"];
                let hash = ext
                    .id
                    .bytes()
                    .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
                div()
                    .class("ext-icon")
                    .style(format!("background: {};", palette[hash % palette.len()]))
                    .child(letter)
            };
            let description = if !ext.description.is_empty() {
                ext.description.clone()
            } else if !enabled {
                "Disabled".to_string()
            } else {
                ext.id.clone()
            };
            let meta = if !enabled {
                "Disabled".to_string()
            } else if !ext.publisher.is_empty() {
                format!("{} · v{}", ext.publisher, ext.version)
            } else {
                format!("v{}", ext.version)
            };
            let row = div()
                .id(format!("ext-row-{i}"))
                .class(if enabled {
                    "ext-row"
                } else {
                    "ext-row ext-row-disabled"
                })
                .child(icon_el)
                .child(
                    div()
                        .class("ext-info")
                        .child(div().class("ext-name").child(display_name))
                        .child(div().class("ext-desc").child(description))
                        .child(
                            div().class("ext-meta").child(if workspace_overridden {
                                format!("{meta} · workspace")
                            } else {
                                meta
                            }),
                        ),
                )
                .child(
                    div()
                        .id(format!("ext-manage-{i}"))
                        .class("ext-gear")
                        .on_click(cx.listener({
                            let id = ext.id.clone();
                            move |this, _, _, cx| {
                                cx.stop_propagation();
                                if this.ext_menu.as_deref() == Some(id.as_str()) {
                                    this.ext_menu = None;
                                } else {
                                    this.ext_menu = Some(id.clone());
                                }
                                cx.notify();
                            }
                        }))
                        .child("⚙"),
                );
            item = item.child(row);
            if menu_open {
                let global_label = if globally_disabled { "Enable" } else { "Disable" };
                let workspace_label = if enabled {
                    "Disable (Workspace)"
                } else {
                    "Enable (Workspace)"
                };
                item = item.child(
                    div()
                        .class("ext-menu")
                        .child(
                            div()
                                .id(format!("ext-menu-global-{i}"))
                                .class("ext-menu-item")
                                .on_click(cx.listener({
                                    let id = ext.id.clone();
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_extension_global(&id, cx);
                                    }
                                }))
                                .child(global_label),
                        )
                        .child(
                            div()
                                .id(format!("ext-menu-workspace-{i}"))
                                .class("ext-menu-item")
                                .on_click(cx.listener({
                                    let id = ext.id.clone();
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_extension_workspace(&id, cx);
                                    }
                                }))
                                .child(workspace_label),
                        ),
                );
            }
            body = body.child(item);
        }
        body
    }
}
