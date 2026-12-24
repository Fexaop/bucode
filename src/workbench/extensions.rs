//! Workbench side of the Bun extension host: lifecycle, document/active-editor
//! sync, command palette contributions, status bar items, applying extension
//! edits, and the Extensions sidebar view.

use std::path::Path;
use std::sync::Arc;

use blenderui::prelude::*;

use crate::model::document::{Position, char_col_from_utf16};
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

        let candidates = [
            self.config_dir.join("extensions"),
            root.join(".bucode").join("extensions"),
        ];
        let dir = candidates.into_iter().find(|dir| {
            dir.is_dir()
                && std::fs::read_dir(dir)
                    .map(|it| it.flatten().any(|e| e.path().is_dir()))
                    .unwrap_or(false)
        });
        let Some(dir) = dir else {
            return;
        };
        let settings = crate::model::settings::raw_settings(&self.config_dir, Some(&root));
        let options = ExtensionHostOptions::default()
            .with_extensions_dir(dir)
            .with_workspace_root(root)
            .with_settings(settings);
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
                self.ext_commands = commands;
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
            ExtHostEvent::Exited { code } => {
                self.exthost = None;
                self.exthost_ready = false;
                self.extensions.clear();
                self.ext_commands.clear();
                self.ext_status_items.clear();
                self.ext_open_docs.clear();
                self.ext_active = None;
                self.push_output(format!("extension host exited ({code:?})"));
            }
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
        let Some(host) = self.exthost.clone() else {
            self.status_message = Some("Extension host is not running".into());
            return;
        };
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        if host.execute_command(command, request_id) {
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

    pub(super) fn render_extensions_body(&mut self, _cx: &mut Context<Self>) -> Div {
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
        body = body.child(
            div()
                .class("section-header")
                .child(format!("INSTALLED ({})", self.extensions.len())),
        );
        let extensions = self.extensions.clone();
        let commands = self.ext_commands.clone();
        for (i, ext) in extensions.iter().enumerate() {
            let cmd_count = commands
                .iter()
                .filter(|c| c.extension.as_deref() == Some(ext.id.as_str()))
                .count();
            let mut row = div().id(format!("ext-row-{i}")).class("ext-row");
            row = row
                .child(
                    div()
                        .class("file-badge fi-ts")
                        .child("EXT"),
                )
                .child(
                    div()
                        .class("ext-info")
                        .child(
                            div()
                                .class("ext-name")
                                .child(format!("{} {}", ext.name, ext.version)),
                        )
                        .child(
                            div().class("ext-meta").child(if cmd_count > 0 {
                                format!("{cmd_count} command(s)")
                            } else {
                                ext.id.clone()
                            }),
                        ),
                );
            body = body.child(row);
        }
        body
    }
}
