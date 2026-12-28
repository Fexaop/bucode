//! Workbench side of the language server integration: server lifecycle,
//! incremental document sync, diagnostics, completion popup, hover popup and
//! the definition/formatting commands.
//!
//! LSP servers run in background threads (see `services::lsp`); their events
//! arrive on the UI thread through BUI's `UiSender` and mutate the workbench
//! from `on_lsp_event`. Rendering reads only model state.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use blenderui::prelude::*;
use serde_json::json;

use crate::model::document::{
    Position, TextDocument, byte_of_col, char_col_from_utf16, display_col, utf16_col,
};
use crate::model::syntax::{Language, TokenKind};
use crate::services::lsp::{
    CompletionItem, Diagnostic, LspCallback, LspClient, LspEvent, LspLocation, LspPosition,
    LspRequestTag, ServerSpec, TextEdit, WorkspaceEdit, command_available, parse_code_actions,
    parse_completion, parse_folding_ranges, parse_hover, parse_locations,
    parse_signature_help, parse_symbols, parse_text_edits, parse_workspace_edit, uri_from_path,
};

use super::{
    CodeLensSpan, CompletionState, ExtLanguagePending, HoverState, InlayHintSpan, LINE_H,
    SemanticTokenSpan, SignatureHelpState, TEXT_PAD, Workbench,
};

const MAX_COMPLETION_ROWS: usize = 12;

fn default_server_command(lang: Language) -> Option<Vec<String>> {
    let cmd: &[&str] = match lang {
        Language::Rust => &["rust-analyzer"],
        Language::C | Language::Cpp => &["clangd"],
        Language::Go => &["gopls"],
        Language::TypeScript | Language::JavaScript => &["typescript-language-server", "--stdio"],
        Language::Python => &["pylsp"],
        Language::Toml => &["taplo", "lsp", "stdio"],
        Language::Json => &["vscode-json-languageserver", "--stdio"],
        Language::Shell => &["bash-language-server", "start"],
        Language::Lua => &["lua-language-server"],
        _ => return None,
    };
    Some(cmd.iter().map(|s| s.to_string()).collect())
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl Workbench {
    pub(super) fn diag_key(path: &Path) -> PathBuf {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    }

    pub(super) fn push_output(&mut self, line: String) {
        self.lsp_output.push(line);
        if self.lsp_output.len() > 2000 {
            let drop = self.lsp_output.len() - 2000;
            self.lsp_output.drain(..drop);
        }
    }

    fn lsp_spec_for(&self, lang: Language) -> Option<ServerSpec> {
        let id = lang.lsp_id()?;
        let command: Vec<String> = self
            .settings
            .lsp_servers
            .get(id)
            .or_else(|| self.settings.lsp_servers.get(lang.name()))
            .cloned()
            .or_else(|| default_server_command(lang))?;
        if command.is_empty() || !command_available(&command[0]) {
            return None;
        }
        Some(ServerSpec {
            language_id: id.to_string(),
            command,
            root: self.workspace.root.clone(),
        })
    }

    /// Start a language server for each open document whose language has none
    /// yet. Cheap when nothing is missing; spawning happens on a worker thread.
    pub(super) fn ensure_lsp_services(&mut self, cx: &mut Context<Self>) {
        let mut wanted: Vec<Language> = Vec::new();
        for open in &self.docs {
            if open.doc.path.is_none() {
                continue;
            }
            let lang = open.doc.language;
            if lang == Language::Plain
                || self.lsp_clients.contains_key(&lang)
                || self.lsp_spawning.contains(&lang)
                || self.lsp_failed.contains(&lang)
            {
                continue;
            }
            if !wanted.contains(&lang) {
                wanted.push(lang);
            }
        }
        for lang in wanted {
            let Some(mut spec) = self.lsp_spec_for(lang) else {
                self.lsp_failed.insert(lang);
                continue;
            };
            if spec.root.is_none() {
                if let Some(parent) = self
                    .docs
                    .iter()
                    .find(|o| o.doc.language == lang)
                    .and_then(|o| o.doc.path.as_ref())
                    .and_then(|p| p.parent())
                {
                    spec.root = Some(parent.to_path_buf());
                }
            }
            self.lsp_spawning.insert(lang);
            let sender = cx.ui_sender();
            let weak = cx.weak_entity();
            let callback: LspCallback = Arc::new(move |event| {
                let sender = sender.clone();
                sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        wb.on_lsp_event(lang, event);
                        cx.notify();
                    });
                });
            });
            let cb = callback.clone();
            let _ = thread::Builder::new()
                .name(format!("bucode-lsp-{}", lang.name()))
                .spawn(move || match LspClient::start(&spec, cb.clone()) {
                    Ok(client) => cb(LspEvent::Started { client }),
                    Err(error) => cb(LspEvent::Failed { error }),
                });
        }
    }

    pub(super) fn on_lsp_event(&mut self, lang: Language, event: LspEvent) {
        match event {
            LspEvent::Started { client } => {
                self.lsp_spawning.remove(&lang);
                self.lsp_clients.insert(lang, client);
                self.lsp_open_docs(lang);
            }
            LspEvent::Failed { error } => {
                if self.lsp_spawning.remove(&lang) {
                    self.lsp_failed.insert(lang);
                    self.status_message =
                        Some(format!("Language server ({}) failed: {}", lang.name(), error));
                    self.push_output(format!("LSP [{}] failed to start: {error}", lang.name()));
                }
            }
            LspEvent::Initialized => {
                self.status_message = Some(format!("Language server ready: {}", lang.name()));
                self.push_output(format!("LSP [{}] initialized", lang.name()));
            }
            LspEvent::Response { tag, result } => self.on_lsp_response(tag, result),
            LspEvent::Diagnostics { path, diagnostics } => {
                if diagnostics.is_empty() {
                    self.diagnostics.remove(&path);
                } else {
                    self.diagnostics.insert(path, diagnostics);
                }
            }
            LspEvent::Log { level, message } => {
                if level <= 2 {
                    self.status_message = Some(message.clone());
                }
                self.push_output(message);
            }
            LspEvent::Exited { code } => {
                self.lsp_spawning.remove(&lang);
                if let Some(client) = self.lsp_clients.remove(&lang) {
                    client.shutdown();
                    self.lsp_failed.insert(lang);
                    if let Some(code) = code {
                        self.push_output(format!("LSP [{}] exited with code {code}", lang.name()));
                    }
                }
            }
        }
    }

    // ---- document sync ------------------------------------------------------

    fn lsp_open_docs(&mut self, lang: Language) {
        for idx in 0..self.docs.len() {
            if self.docs[idx].doc.language == lang {
                self.lsp_did_open(idx);
            }
        }
    }

    pub(super) fn lsp_did_open(&self, idx: usize) {
        let Some(open) = self.docs.get(idx) else {
            return;
        };
        let Some(path) = open.doc.path.as_ref() else {
            return;
        };
        let Some(client) = self.lsp_clients.get(&open.doc.language) else {
            return;
        };
        let Some(lang_id) = open.doc.language.lsp_id() else {
            return;
        };
        client.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri_from_path(path),
                    "languageId": lang_id,
                    "version": open.doc.version,
                    "text": open.doc.text(),
                }
            }),
        );
    }

    pub(super) fn lsp_did_save(&self, path: &Path) {
        let Some(open) = self
            .docs
            .iter()
            .find(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == Self::diag_key(path)))
        else {
            return;
        };
        let Some(client) = self.lsp_clients.get(&open.doc.language) else {
            return;
        };
        client.notify(
            "textDocument/didSave",
            json!({ "textDocument": { "uri": uri_from_path(path) } }),
        );
    }

    pub(super) fn lsp_did_close(&mut self, path: &Path, lang: Language) {
        if let Some(client) = self.lsp_clients.get(&lang) {
            client.notify(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri_from_path(path) } }),
            );
        }
        let key = Self::diag_key(path);
        self.diagnostics.remove(&key);
        if self
            .completion
            .as_ref()
            .is_some_and(|c| Self::diag_key(&c.path) == key)
        {
            self.completion = None;
        }
        if self
            .hover
            .as_ref()
            .is_some_and(|h| Self::diag_key(&h.path) == key)
        {
            self.hover = None;
        }
        if self
            .signature_help
            .as_ref()
            .is_some_and(|s| Self::diag_key(&s.path) == key)
        {
            self.signature_help = None;
        }
        self.references.retain(|loc| Self::diag_key(&loc.path) != key);
        if self
            .rename_target
            .as_ref()
            .is_some_and(|(p, _, _)| Self::diag_key(p) == key)
        {
            self.rename_target = None;
        }
    }

    /// Send accumulated incremental changes for every open document to its
    /// language server. Non-blocking (channel sends only). Changes stay
    /// readable until the render loop clears them after extension-host sync.
    pub(super) fn lsp_sync_changes(&mut self) {
        for idx in 0..self.docs.len() {
            if !self.docs[idx].doc.has_changes() {
                continue;
            }
            let open = &self.docs[idx];
            let Some(path) = open.doc.path.as_ref() else {
                continue;
            };
            let Some(client) = self.lsp_clients.get(&open.doc.language) else {
                continue;
            };
            let uri = uri_from_path(path);
            let content_changes: Vec<serde_json::Value> = open
                .doc
                .changes()
                .iter()
                .map(|ch| {
                    json!({
                        "range": {
                            "start": { "line": ch.start.line, "character": ch.start_utf16 },
                            "end": { "line": ch.end.line, "character": ch.end_utf16 },
                        },
                        "text": ch.inserted,
                    })
                })
                .collect();
            if content_changes.is_empty() {
                continue;
            }
            client.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": open.doc.version },
                    "contentChanges": content_changes,
                }),
            );
        }
    }

    /// Clear the per-document incremental change log after every consumer
    /// (LSP and extension host) has sent this render's batch.
    pub(super) fn clear_doc_changes(&mut self) {
        for open in &mut self.docs {
            open.doc.clear_changes();
        }
    }

    pub(super) fn lsp_shutdown_all(&mut self) {
        for (_, client) in self.lsp_clients.drain() {
            client.shutdown();
        }
        self.lsp_spawning.clear();
        self.lsp_failed.clear();
        self.diagnostics.clear();
        self.completion = None;
        self.hover = None;
        self.signature_help = None;
        self.signature_help_pending = false;
        self.references.clear();
        self.code_actions.clear();
        self.rename_target = None;
    }

    // ---- requests -----------------------------------------------------------

    fn active_doc_lsp_target(&self) -> Option<(usize, PathBuf, Language, Position)> {
        let idx = self.active?;
        let open = self.docs.get(idx)?;
        let path = open.doc.path.clone()?;
        Some((idx, path, open.doc.language, open.doc.cursor()))
    }

    pub(super) fn lsp_goto_definition(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/definition",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                }),
                LspRequestTag::Definition { path: path.clone(), pos },
            );
            true
        } else {
            false
        };
        let sent_ext = self.request_ext_language(
            "definition",
            &path,
            Some(pos),
            ExtLanguagePending::Definition {
                path: path.clone(),
                pos,
            },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_trigger_completion(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        self.completion = None;
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/completion",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                }),
                LspRequestTag::Completion { path: path.clone(), pos },
            );
            true
        } else {
            false
        };
        let sent_ext = self.request_ext_language(
            "completion",
            &path,
            Some(pos),
            ExtLanguagePending::Completion {
                path: path.clone(),
                pos,
            },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_request_hover(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/hover",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                }),
                LspRequestTag::Hover { path: path.clone(), pos },
            );
            true
        } else {
            false
        };
        let sent_ext = self.request_ext_language(
            "hover",
            &path,
            Some(pos),
            ExtLanguagePending::Hover {
                path: path.clone(),
                pos,
            },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_request_signature_help(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/signatureHelp",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                }),
                LspRequestTag::SignatureHelp {
                    path: path.clone(),
                    pos,
                },
            );
            true
        } else {
            false
        };
        let sent_ext = self.request_ext_language(
            "signatureHelp",
            &path,
            Some(pos),
            ExtLanguagePending::SignatureHelp {
                path: path.clone(),
                pos,
            },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn maybe_trigger_signature_help(
        &mut self,
        ch: &str,
        cx: &mut Context<Self>,
    ) {
        if matches!(ch, "(" | ",") {
            // Defer to after document sync in the next render so providers see
            // the inserted trigger character instead of the previous snapshot.
            self.signature_help_pending = true;
            cx.notify();
        }
    }

    pub(super) fn flush_pending_signature_help(&mut self, cx: &mut Context<Self>) {
        if self.signature_help_pending {
            self.signature_help_pending = false;
            self.lsp_request_signature_help(cx);
        }
    }

    pub(super) fn lsp_request_formatting_for(&mut self, idx: usize, path: PathBuf, save_after: bool) {
        let sent_lsp = if let Some(open) = self.docs.get(idx) {
            if let Some(client) = self.lsp_clients.get(&open.doc.language).cloned() {
                client.request(
                    "textDocument/formatting",
                    json!({
                        "textDocument": { "uri": uri_from_path(&path) },
                        "options": { "tabSize": 4, "insertSpaces": true },
                    }),
                    LspRequestTag::Formatting {
                        path: path.clone(),
                        save_after,
                    },
                );
                true
            } else {
                false
            }
        } else {
            false
        };
        let sent_ext = self.request_ext_language(
            "formatting",
            &path,
            None,
            ExtLanguagePending::Formatting {
                path: path.clone(),
                save_after,
            },
        );
        if !sent_lsp && !sent_ext && save_after {
            self.formatting_before_save = true;
            self.save_doc(idx);
            self.formatting_before_save = false;
        }
    }

    pub(super) fn lsp_request_symbols(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((_, path, lang, _)) = self.active_doc_lsp_target() else {
            return;
        };
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/documentSymbol",
                json!({ "textDocument": { "uri": uri_from_path(&path) } }),
                LspRequestTag::DocumentSymbol { path: path.clone() },
            );
            true
        } else {
            false
        };
        let sent_ext = self.request_ext_language(
            "documentSymbol",
            &path,
            None,
            ExtLanguagePending::DocumentSymbol { path: path.clone() },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_format_document(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, _)) = self.active_doc_lsp_target() else {
            return;
        };
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/formatting",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "options": { "tabSize": 4, "insertSpaces": true },
                }),
                LspRequestTag::Formatting {
                    path: path.clone(),
                    save_after: false,
                },
            );
            true
        } else {
            false
        };
        let sent_ext = self.request_ext_language(
            "formatting",
            &path,
            None,
            ExtLanguagePending::Formatting {
                path: path.clone(),
                save_after: false,
            },
        );
        let _ = idx;
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_format_selection(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, _)) = self.active_doc_lsp_target() else {
            return;
        };
        let Some((start, end)) = self.docs[idx].doc.selected_range() else {
            self.status_message = Some("No selection to format".into());
            return;
        };
        let start_line = self.docs[idx].doc.line(start.line).into_owned();
        let end_line = self.docs[idx].doc.line(end.line).into_owned();
        let start_char = utf16_col(&start_line, start.col);
        let end_char = utf16_col(&end_line, end.col);
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/rangeFormatting",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "range": {
                        "start": { "line": start.line, "character": start_char },
                        "end": { "line": end.line, "character": end_char },
                    },
                    "options": { "tabSize": 4, "insertSpaces": true },
                }),
                LspRequestTag::RangeFormatting { path: path.clone() },
            );
            true
        } else {
            false
        };
        let sent_ext = self.request_ext_language_in_range(
            "rangeFormatting",
            &path,
            None,
            Some((start, end)),
            ExtLanguagePending::FormattingRange { path: path.clone() },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    fn active_path_matches(&self, path: &Path) -> bool {
        self.active_doc()
            .and_then(|o| o.doc.path.as_ref())
            .is_some_and(|p| Self::diag_key(p) == Self::diag_key(path))
    }

    fn reject_no_lsp_target(&mut self) -> bool {
        if self.active.is_none() || self.active_doc().is_none() {
            self.status_message = Some("No active editor".into());
            return true;
        }
        if self.active_doc().is_some_and(|o| o.doc.path.is_none()) {
            self.status_message = Some("No language server for untitled document".into());
            return true;
        }
        false
    }

    fn active_lsp_target(&self) -> Option<(PathBuf, Language, Position)> {
        let open = self.active_doc()?;
        let path = open.doc.path.clone()?;
        Some((path, open.doc.language, open.doc.cursor()))
    }

    fn resolved_lsp_position(open: &super::OpenDoc, pos: Position) -> LspPosition {
        let line_text = open.doc.line(pos.line).into_owned();
        LspPosition {
            line: pos.line as u32,
            character: utf16_col(&line_text, pos.col),
        }
    }

    pub(super) fn lsp_rename_symbol(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        if self.reject_no_lsp_target() {
            return;
        }
        let Some((path, lang, pos)) = self.active_lsp_target() else {
            return;
        };
        if !self.lsp_clients.contains_key(&lang) && !self.exthost_ready {
            self.status_message = Some(format!("No language server for {}", lang.name()));
            return;
        }
        let Some(open) = self.active_doc() else {
            return;
        };
        let lsp_pos = Self::resolved_lsp_position(open, pos);
        self.rename_target = Some((path, lang, lsp_pos));
        self.open_input(super::InputPurpose::RenameSymbol, "Rename Symbol", "");
    }

    pub(super) fn lsp_submit_rename(&mut self, new_name: &str) {
        let Some((path, lang, pos)) = self.rename_target.take() else {
            self.status_message = Some("No rename target".into());
            return;
        };
        if new_name.is_empty() {
            self.status_message = Some("Rename cancelled".into());
            return;
        }
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/rename",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": pos.character },
                    "newName": new_name,
                }),
                LspRequestTag::Rename {
                    path,
                    pos,
                    new_name: new_name.to_string(),
                },
            );
            return;
        }
        if !self.send_ext_language_request(
            "rename",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            pos.line,
            pos.character,
            None,
            json!({ "newName": new_name }),
            LspRequestTag::Rename {
                path: path.clone(),
                pos,
                new_name: new_name.to_string(),
            },
        ) {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_find_references(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        if self.reject_no_lsp_target() {
            return;
        }
        let Some((path, lang, pos)) = self.active_lsp_target() else {
            return;
        };
        let Some(open) = self.active_doc() else {
            return;
        };
        let lsp_pos = Self::resolved_lsp_position(open, pos);
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": lsp_pos.line, "character": lsp_pos.character },
                    "context": { "includeDeclaration": true },
                }),
                LspRequestTag::References {
                    path: path.clone(),
                    pos: lsp_pos,
                },
            );
            true
        } else {
            false
        };
        let sent_ext = self.request_ext_language(
            "references",
            &path,
            Some(pos),
            ExtLanguagePending::References {
                path: path.clone(),
                pos,
            },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_code_actions(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        if self.reject_no_lsp_target() {
            return;
        }
        let Some((path, lang, cursor)) = self.active_lsp_target() else {
            return;
        };
        let Some(open) = self.active_doc() else {
            return;
        };
        let (start, end) = open.doc.selected_range().unwrap_or((cursor, cursor));
        let start_lsp = Self::resolved_lsp_position(open, start);
        let end_lsp = Self::resolved_lsp_position(open, end);
        let diagnostics: Vec<serde_json::Value> = self
            .diagnostics_for(&path)
            .iter()
            .filter(|d| {
                d.range.start.line <= end_lsp.line && d.range.end.line >= start_lsp.line
            })
            .map(|d| d.to_lsp_json())
            .collect();
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/codeAction",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "range": {
                        "start": { "line": start_lsp.line, "character": start_lsp.character },
                        "end": { "line": end_lsp.line, "character": end_lsp.character },
                    },
                    "context": { "diagnostics": diagnostics },
                }),
                LspRequestTag::CodeAction {
                    path,
                    pos: start_lsp,
                },
            );
            return;
        }
        if !self.send_ext_language_request(
            "codeAction",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            start_lsp.line,
            start_lsp.character,
            Some((end_lsp.line, end_lsp.character)),
            json!({
                "diagnostics": diagnostics,
                "triggerKind": 1,
            }),
            LspRequestTag::CodeAction {
                path: path.clone(),
                pos: start_lsp,
            },
        ) {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn send_lsp_command(
        &mut self,
        command: String,
        arguments: Vec<serde_json::Value>,
    ) -> bool {
        let Some(lang) = self.active_doc().map(|o| o.doc.language) else {
            self.status_message = Some("No active editor".into());
            return false;
        };
        let Some(client) = self.lsp_clients.get(&lang).cloned() else {
            self.status_message = Some(format!("No language server for {}", lang.name()));
            return false;
        };
        client.request(
            "workspace/executeCommand",
            json!({ "command": command, "arguments": arguments }),
            LspRequestTag::ExecuteCommand {
                command: command.clone(),
            },
        );
        true
    }

    pub(super) fn apply_code_action(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(action) = self.code_actions.get(idx).cloned() else {
            return;
        };
        let mut edit_status = None;
        if let Some(edit) = &action.edit {
            let stats = self.apply_workspace_edit(edit);
            edit_status = Some(Self::format_workspace_edit_status(
                &format!("Applied code action: {}", action.title),
                &stats,
            ));
        }
        let mut command_sent = false;
        let mut command_name = None;
        if let Some((command, arguments)) = action.command.clone() {
            command_name = Some(command.clone());
            let is_extension_command = self
                .ext_commands
                .iter()
                .any(|contrib| contrib.command == command);
            let language = self.active_doc().map(|open| open.doc.language);
            let has_lsp_client = language.is_some_and(|lang| self.lsp_clients.contains_key(&lang));
            if is_extension_command || (!has_lsp_client && self.exthost_ready) {
                self.run_extension_command_with_args(&command, arguments, cx);
                command_sent = true;
            } else {
                command_sent = self.send_lsp_command(command, arguments);
            }
        }
        if let Some(status) = edit_status {
            self.status_message = Some(status);
        } else if let Some(command) = command_name {
            if command_sent {
                self.status_message = Some(format!("Running command: {command}"));
            }
        } else {
            self.status_message = Some("Code action has no edit or command".into());
        }
        cx.notify();
    }

    fn format_workspace_edit_status(prefix: &str, stats: &WorkspaceEditStats) -> String {
        let base = format!(
            "{prefix} ({} file(s), {} edit(s))",
            stats.files, stats.edits
        );
        if stats.errors.is_empty() {
            base
        } else {
            let first = stats.errors.first().map(String::as_str).unwrap_or("");
            format!("{base} with {} error(s): {first}", stats.errors.len())
        }
    }

    /// Apply a parsed WorkspaceEdit to open buffers and unopened files on disk.
    fn apply_workspace_edit(&mut self, edit: &WorkspaceEdit) -> WorkspaceEditStats {
        let mut stats = WorkspaceEditStats::default();
        let mut open_changed = false;
        for (path, edits) in &edit.files {
            if edits.is_empty() {
                continue;
            }
            let key = Self::diag_key(path);
            if let Some(idx) = self
                .docs
                .iter()
                .position(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
            {
                apply_edits_to_doc(&mut self.docs[idx].doc, edits);
                self.docs[idx].max_line_cols =
                    super::compute_max_line_cols(&self.docs[idx].doc);
                stats.files += 1;
                stats.edits += edits.len();
                open_changed = true;
                continue;
            }
            match std::fs::read_to_string(path) {
                Ok(text) => {
                    let mut doc = TextDocument::from_text(Some(path.clone()), &text);
                    apply_edits_to_doc(&mut doc, edits);
                    match std::fs::write(path, doc.text()) {
                        Ok(()) => {
                            stats.files += 1;
                            stats.edits += edits.len();
                        }
                        Err(e) => stats.errors.push(format!("{}: {e}", path.display())),
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => stats.errors.push(format!("{}: {e}", path.display())),
            }
        }
        if open_changed {
            self.ensure_cursor_visible();
        }
        stats
    }

    fn show_completion_items(&mut self, items: Vec<CompletionItem>, path: PathBuf, pos: Position) {
        let key = Self::diag_key(&path);
        let matches_active = self
            .active_doc()
            .and_then(|o| o.doc.path.as_ref())
            .is_some_and(|p| Self::diag_key(p) == key);
        if !matches_active {
            return;
        }
        if items.is_empty() {
            if self.completion.is_none() {
                self.status_message = Some("No suggestions".into());
            }
            return;
        }
        let Some(idx) = self.active else { return };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let mut col = pos.col.min(line_text.chars().count());
        while col > 0 && is_word_char(line_text.chars().nth(col - 1).unwrap_or(' ')) {
            col -= 1;
        }
        let mut merged = items;
        if let Some(existing) = self.completion.take() {
            if Self::diag_key(&existing.path) == key && existing.pos == pos {
                let mut all = existing.items;
                all.extend(merged);
                merged = all;
            }
        }
        let mut seen = std::collections::HashSet::new();
        merged.retain(|item| seen.insert((item.label.clone(), item.insert_text.clone())));
        let filtered: Vec<usize> = (0..merged.len()).collect();
        self.completion = Some(CompletionState {
            items: merged,
            filtered,
            selected: 0,
            query: String::new(),
            prefix_start: Position::new(pos.line, col),
            pos,
            path,
        });
    }

    fn show_hover_text(&mut self, path: PathBuf, pos: Position, text: String) {
        self.hover = Some(HoverState { text, pos, path });
    }

    fn apply_definition_locations(&mut self, locations: Vec<LspLocation>) {
        let Some(loc) = locations.first() else {
            self.status_message = Some("No definition found".into());
            return;
        };
        let target = loc.path.clone();
        let line = loc.range.start.line as usize;
        let utf16 = loc.range.start.character;
        self.load_file(&target);
        if let Some(idx) = self.active {
            let line_count = self.docs[idx].doc.line_count();
            let line = line.min(line_count.saturating_sub(1));
            let line_text = self.docs[idx].doc.line(line).into_owned();
            let col = char_col_from_utf16(&line_text, utf16);
            self.docs[idx].doc.set_cursor(Position::new(line, col), false);
            self.docs[idx].scroll_y =
                (line as f32 * LINE_H - self.geom.vp_h * 0.35).max(0.0);
            self.clamp_scroll();
            self.ensure_cursor_visible();
            self.status_message = Some(format!(
                "Definition: {}:{}",
                self.docs[idx].doc.name(),
                line + 1
            ));
        }
    }

    fn show_reference_locations(&mut self, path: &Path, locations: Vec<LspLocation>) {
        if !self.active_path_matches(path) {
            return;
        }
        if locations.is_empty() {
            self.references.clear();
            self.status_message = Some("No references found".into());
            return;
        }
        self.references = locations;
        self.open_palette(super::PaletteMode::References);
    }

    fn finish_formatting(
        &mut self,
        path: &Path,
        edits: Vec<TextEdit>,
        save_after: bool,
    ) {
        if !edits.is_empty() {
            self.apply_formatting_edits(path, &edits, "Formatted document");
        }
        if save_after {
            let idx = self.docs.iter().position(|o| {
                o.doc
                    .path
                    .as_ref()
                    .is_some_and(|p| Self::diag_key(p) == Self::diag_key(path))
            });
            if let Some(idx) = idx {
                self.formatting_before_save = true;
                self.save_doc(idx);
                self.formatting_before_save = false;
            }
        }
    }

    pub(super) fn on_ext_language_response(
        &mut self,
        pending: super::ExtLanguagePending,
        result: serde_json::Value,
    ) {
        use super::ExtLanguagePending;
        match pending {
            ExtLanguagePending::Completion { path, pos } => {
                if result.is_null() {
                    if self.completion.is_none() {
                        self.status_message = Some("No suggestions".into());
                    }
                    return;
                }
                let items = parse_completion(&result);
                self.show_completion_items(items, path, pos);
            }
            ExtLanguagePending::Hover { path, pos } => {
                let text = parse_hover(&result).or_else(|| {
                    result
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string)
                });
                match text {
                    Some(text) => self.show_hover_text(path, pos, text),
                    None => {
                        if self.hover.is_none() {
                            self.status_message = Some("No hover information".into());
                        }
                    }
                }
            }
            ExtLanguagePending::Definition { path: _, pos: _ } => {
                let locations = parse_locations(&result);
                self.apply_definition_locations(locations);
            }
            ExtLanguagePending::References { path, pos: _ } => {
                let locations = parse_locations(&result);
                self.show_reference_locations(&path, locations);
            }
            ExtLanguagePending::DocumentSymbol { path } => {
                let uri = uri_from_path(&path);
                let symbols = parse_symbols(&result, Some(&uri));
                if symbols.is_empty() {
                    self.status_message = Some("No symbols found".into());
                    return;
                }
                self.symbols = symbols;
                self.open_palette(super::PaletteMode::Symbols);
            }
            ExtLanguagePending::Formatting { path, save_after } => {
                let edits = parse_text_edits(&result);
                self.finish_formatting(&path, edits, save_after);
            }
            ExtLanguagePending::FormattingRange { path } => {
                let edits = parse_text_edits(&result);
                if !edits.is_empty() {
                    self.apply_formatting_edits(&path, &edits, "Formatted selection");
                }
            }
            ExtLanguagePending::FoldingRanges { path, version } => {
                if result.is_null() {
                    return;
                }
                let key = Self::diag_key(&path);
                let Some(idx) = self.docs.iter().position(|o| {
                    o.doc
                        .path
                        .as_ref()
                        .is_some_and(|p| Self::diag_key(p) == key)
                }) else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                let line_count = self.docs[idx].doc.line_count();
                let ranges = parse_folding_ranges(&result, line_count);
                self.docs[idx].extension_folds = Some((version, ranges));
                self.docs[idx].fold_ranges_version = None;
                self.docs[idx].wrap_key = None;
                if self.active == Some(idx) {
                    self.refresh_active_wrap();
                }
            }
            ExtLanguagePending::SemanticTokens { path, version } => {
                if result.is_null() {
                    return;
                }
                let key = Self::diag_key(&path);
                let Some(idx) = self.docs.iter().position(|o| {
                    o.doc
                        .path
                        .as_ref()
                        .is_some_and(|p| Self::diag_key(p) == key)
                }) else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                let tokens = parse_semantic_tokens(&result, &self.docs[idx].doc);
                self.docs[idx].semantic_tokens = Some((version, tokens));
            }
            ExtLanguagePending::SignatureHelp { path, pos } => {
                let Some(data) = parse_signature_help(&result) else {
                    return;
                };
                if !self.active_path_matches(&path) {
                    return;
                }
                self.signature_help = Some(SignatureHelpState { data, pos, path });
            }
            ExtLanguagePending::InlayHints { path, version } => {
                if result.is_null() {
                    return;
                }
                let key = Self::diag_key(&path);
                let Some(idx) = self.docs.iter().position(|o| {
                    o.doc
                        .path
                        .as_ref()
                        .is_some_and(|p| Self::diag_key(p) == key)
                }) else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                let hints = parse_inlay_hints(&result, &self.docs[idx].doc);
                self.docs[idx].inlay_hints = Some((version, hints));
            }
            ExtLanguagePending::CodeLenses { path, version } => {
                if result.is_null() {
                    return;
                }
                let key = Self::diag_key(&path);
                let Some(idx) = self.docs.iter().position(|o| {
                    o.doc
                        .path
                        .as_ref()
                        .is_some_and(|p| Self::diag_key(p) == key)
                }) else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                let lenses = parse_code_lenses(&result, &self.docs[idx].doc);
                self.docs[idx].code_lenses = Some((version, lenses));
            }
        }
    }

    pub(super) fn execute_code_lens_command(
        &mut self,
        command: &str,
        arguments: Vec<serde_json::Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if crate::model::commands::find(command).is_some() {
            self.execute_command(command, window, cx);
        } else {
            self.run_extension_command_with_args(command, arguments, cx);
        }
    }

    pub(super) fn on_lsp_response(&mut self, tag: LspRequestTag, result: Result<serde_json::Value, String>) {
        match tag {
            LspRequestTag::Completion { path, pos } => {
                let Ok(value) = result else {
                    self.status_message = Some("Completion request failed".into());
                    return;
                };
                let items = parse_completion(&value);
                let key = Self::diag_key(&path);
                let matches_active = self
                    .active_doc()
                    .and_then(|o| o.doc.path.as_ref())
                    .is_some_and(|p| Self::diag_key(p) == key);
                if !matches_active {
                    return;
                }
                let same_popup = self.completion.as_ref().is_some_and(|existing| {
                    Self::diag_key(&existing.path) == key && existing.pos == pos
                });
                if items.is_empty() {
                    if !same_popup {
                        self.status_message = Some("No suggestions".into());
                    }
                    return;
                }
                if same_popup {
                    if let Some(existing) = self.completion.as_mut() {
                        for item in items {
                            let duplicate = existing.items.iter().any(|have| {
                                have.label == item.label
                                    && have.detail == item.detail
                                    && have.insert_text == item.insert_text
                            });
                            if !duplicate {
                                existing.items.push(item);
                            }
                        }
                        if existing.query.is_empty() {
                            existing.filtered = (0..existing.items.len()).collect();
                        } else {
                            Self::refilter_completion(existing);
                        }
                    }
                    return;
                }
                let Some(idx) = self.active else { return };
                let line_text = self.docs[idx].doc.line(pos.line).into_owned();
                let mut col = pos.col.min(line_text.chars().count());
                while col > 0 && is_word_char(line_text.chars().nth(col - 1).unwrap_or(' ')) {
                    col -= 1;
                }
                let filtered: Vec<usize> = (0..items.len()).collect();
                self.completion = Some(CompletionState {
                    items,
                    filtered,
                    selected: 0,
                    query: String::new(),
                    prefix_start: Position::new(pos.line, col),
                    pos,
                    path,
                });
            }
            LspRequestTag::Hover { path, pos } => {
                let Ok(value) = result else {
                    self.status_message = Some("Hover request failed".into());
                    return;
                };
                match parse_hover(&value) {
                    Some(text) => self.hover = Some(HoverState { text, pos, path }),
                    None => self.status_message = Some("No hover information".into()),
                }
            }
            LspRequestTag::SignatureHelp { path, pos } => {
                let Ok(value) = result else {
                    self.status_message = Some("Signature help request failed".into());
                    return;
                };
                if !self.active_path_matches(&path) {
                    return;
                }
                if let Some(data) = parse_signature_help(&value) {
                    self.signature_help = Some(SignatureHelpState { data, pos, path });
                }
            }
            LspRequestTag::Definition { path: _, pos: _ } => {
                let Ok(value) = result else {
                    self.status_message = Some("Definition request failed".into());
                    return;
                };
                let locations = parse_locations(&value);
                let Some(loc) = locations.first() else {
                    self.status_message = Some("No definition found".into());
                    return;
                };
                let target = loc.path.clone();
                let line = loc.range.start.line as usize;
                let utf16 = loc.range.start.character;
                self.load_file(&target);
                if let Some(idx) = self.active {
                    let line_count = self.docs[idx].doc.line_count();
                    let line = line.min(line_count.saturating_sub(1));
                    let line_text = self.docs[idx].doc.line(line).into_owned();
                    let col = char_col_from_utf16(&line_text, utf16);
                    self.docs[idx].doc.set_cursor(Position::new(line, col), false);
                    self.docs[idx].scroll_y =
                        (line as f32 * LINE_H - self.geom.vp_h * 0.35).max(0.0);
                    self.clamp_scroll();
                    self.ensure_cursor_visible();
                    self.status_message = Some(format!(
                        "Definition: {}:{}",
                        self.docs[idx].doc.name(),
                        line + 1
                    ));
                }
            }
            LspRequestTag::Formatting { path, save_after } => {
                let edits = match &result {
                    Ok(value) => parse_text_edits(value),
                    Err(e) => {
                        self.status_message = Some(format!("Formatting failed: {e}"));
                        Vec::new()
                    }
                };
                if let Ok(_) = result {
                    if !edits.is_empty() {
                        self.apply_formatting_edits(&path, &edits, "Formatted document");
                    }
                }
                if save_after {
                    let idx = self.docs.iter().position(|o| {
                        o.doc
                            .path
                            .as_ref()
                            .is_some_and(|p| Self::diag_key(p) == Self::diag_key(&path))
                    });
                    if let Some(idx) = idx {
                        self.formatting_before_save = true;
                        self.save_doc(idx);
                        self.formatting_before_save = false;
                    }
                }
            }
            LspRequestTag::RangeFormatting { path } => {
                let edits = match &result {
                    Ok(value) => parse_text_edits(value),
                    Err(e) => {
                        self.status_message = Some(format!("Formatting failed: {e}"));
                        Vec::new()
                    }
                };
                if result.is_ok() && !edits.is_empty() {
                    self.apply_formatting_edits(&path, &edits, "Formatted selection");
                }
            }
            LspRequestTag::DocumentSymbol { path } => {
                let Ok(value) = result else {
                    self.status_message = Some("Document symbols request failed".into());
                    return;
                };
                let uri = uri_from_path(&path);
                let syms = parse_symbols(&value, Some(&uri));
                if syms.is_empty() {
                    self.status_message = Some("No symbols found".into());
                    return;
                }
                self.symbols = syms;
                self.open_palette(super::PaletteMode::Symbols);
            }
            LspRequestTag::Rename { path, new_name, .. } => {
                let value = match result {
                    Ok(value) => value,
                    Err(e) => {
                        self.status_message = Some(format!("Rename failed: {e}"));
                        return;
                    }
                };
                if !self.active_path_matches(&path) {
                    return;
                }
                let edit = parse_workspace_edit(&value);
                if edit.is_empty() {
                    self.status_message = Some("No rename available".into());
                    return;
                }
                let stats = self.apply_workspace_edit(&edit);
                self.status_message = Some(Self::format_workspace_edit_status(
                    &format!("Renamed symbol to {new_name}"),
                    &stats,
                ));
            }
            LspRequestTag::References { path, .. } => {
                let value = match result {
                    Ok(value) => value,
                    Err(e) => {
                        self.status_message = Some(format!("Find references failed: {e}"));
                        return;
                    }
                };
                if !self.active_path_matches(&path) {
                    return;
                }
                let locations = parse_locations(&value);
                if locations.is_empty() {
                    self.references.clear();
                    self.status_message = Some("No references found".into());
                    return;
                }
                self.references = locations;
                self.open_palette(super::PaletteMode::References);
            }
            LspRequestTag::CodeAction { path, .. } => {
                let value = match result {
                    Ok(value) => value,
                    Err(e) => {
                        self.status_message = Some(format!("Code actions failed: {e}"));
                        return;
                    }
                };
                if !self.active_path_matches(&path) {
                    return;
                }
                let actions = parse_code_actions(&value);
                if actions.is_empty() {
                    self.status_message = Some("No code actions available".into());
                    return;
                }
                self.code_actions = actions;
                self.open_palette(super::PaletteMode::CodeActions);
            }
            LspRequestTag::ExecuteCommand { command } => match result {
                Ok(_) => self.status_message = Some(format!("Command completed: {command}")),
                Err(e) => self.status_message = Some(format!("Command failed: {e}")),
            },
        }
    }

    fn apply_formatting_edits(
        &mut self,
        path: &Path,
        edits: &[crate::services::lsp::TextEdit],
        status: &str,
    ) {
        let key = Self::diag_key(path);
        let Some(idx) = self
            .docs
            .iter()
            .position(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
        else {
            return;
        };
        apply_edits_to_doc(&mut self.docs[idx].doc, edits);
        self.ensure_cursor_visible();
        self.status_message = Some(status.to_string());
    }

    // ---- completion ---------------------------------------------------------

    fn refilter_completion(state: &mut CompletionState) {
        let q = state.query.to_lowercase();
        state.filtered = state
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                if q.is_empty() {
                    return true;
                }
                let hay = item.filter_text.to_lowercase();
                hay.starts_with(&q) || hay.contains(&q)
            })
            .map(|(i, _)| i)
            .collect();
        state.selected = 0;
    }

    pub(super) fn accept_completion_at(&mut self, item_idx: usize, cx: &mut Context<Self>) {
        let Some(state) = self.completion.clone() else {
            return;
        };
        let Some(item) = state.items.get(item_idx).cloned() else {
            return;
        };
        let Some(active) = self.active else {
            return;
        };
        let active_key = self.docs[active]
            .doc
            .path
            .as_ref()
            .map(|p| Self::diag_key(p));
        if active_key != Some(Self::diag_key(&state.path)) {
            self.completion = None;
            return;
        }
        let (start, end, text) = if let Some((range, new_text)) = &item.text_edit {
            let line_count = self.docs[active].doc.line_count();
            let sl = (range.start.line as usize).min(line_count.saturating_sub(1));
            let el = (range.end.line as usize).min(line_count.saturating_sub(1));
            let start_line = self.docs[active].doc.line(sl).into_owned();
            let end_line = self.docs[active].doc.line(el).into_owned();
            let sc = char_col_from_utf16(&start_line, range.start.character);
            let ec = char_col_from_utf16(&end_line, range.end.character);
            (
                Position::new(sl, sc),
                Position::new(el, ec),
                new_text.clone(),
            )
        } else {
            (
                self.docs[active].doc.clamp_pos(state.prefix_start),
                self.docs[active].doc.clamp_pos(state.pos),
                item.insert_text.clone(),
            )
        };
        self.docs[active].doc.apply_edit(start, end, &text);
        self.completion = None;
        self.ensure_cursor_visible();
        cx.notify();
    }

    /// Keys while the completion popup is open. Returns true when consumed.
    pub(super) fn completion_key(
        &mut self,
        e: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers.clone();
        match key {
            "Escape" => {
                self.completion = None;
                cx.notify();
                true
            }
            "Up" | "Prior" | "Page_Up" => {
                if let Some(state) = self.completion.as_mut() {
                    if !state.filtered.is_empty() {
                        state.selected = if state.selected == 0 {
                            state.filtered.len() - 1
                        } else {
                            state.selected - 1
                        };
                    }
                }
                cx.notify();
                true
            }
            "Down" | "Next" | "Page_Down" => {
                if let Some(state) = self.completion.as_mut() {
                    if !state.filtered.is_empty() {
                        state.selected = (state.selected + 1) % state.filtered.len();
                    }
                }
                cx.notify();
                true
            }
            "Return" | "KP_Enter" | "Tab" => {
                let item_idx = self
                    .completion
                    .as_ref()
                    .and_then(|s| s.filtered.get(s.selected).copied());
                if let Some(item_idx) = item_idx {
                    self.accept_completion_at(item_idx, cx);
                } else {
                    self.completion = None;
                }
                cx.notify();
                true
            }
            "BackSpace" => {
                let mut close = false;
                if let Some(state) = self.completion.as_mut() {
                    if state.query.is_empty() {
                        close = true;
                    } else {
                        state.query.pop();
                        Self::refilter_completion(state);
                    }
                }
                if close {
                    self.completion = None;
                    return false;
                }
                cx.notify();
                true
            }
            "space" if !mods.control && !mods.alt => {
                if let Some(state) = self.completion.as_mut() {
                    state.query.push(' ');
                    Self::refilter_completion(state);
                }
                cx.notify();
                true
            }
            _ => {
                if !mods.control && !mods.alt && !mods.shift {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            if let Some(state) = self.completion.as_mut() {
                                state.query.push_str(ch);
                                Self::refilter_completion(state);
                            }
                            cx.notify();
                            return true;
                        }
                    }
                }
                // Any other key (navigation, shortcuts) dismisses the popup
                // and is handled normally.
                self.completion = None;
                false
            }
        }
    }

    pub(super) fn render_completion_popup(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let state = self.completion.clone()?;
        let idx = self.active?;
        let open = &self.docs[idx];
        let vp_w = self.geom.vp_w;
        let vp_h = self.geom.vp_h;
        let line_idx = state.pos.line.min(open.doc.line_count().saturating_sub(1));
        let line = open.doc.line(line_idx).into_owned();
        let disp = display_col(&line, state.pos.col);
        let mut x = self.gutter_w + TEXT_PAD + disp as f32 * self.char_w - open.scroll_x;
        x = x.clamp(4.0, (vp_w - 380.0).max(4.0));
        let rows_shown = state.filtered.len().min(MAX_COMPLETION_ROWS).max(1);
        let doc_selected = !state.filtered.is_empty();
        let doc_lines = if doc_selected {
            state
                .items
                .get(state.filtered[state.selected.min(state.filtered.len() - 1)])
                .map(|it| it.documentation.clone())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let has_doc = !doc_lines.trim().is_empty();
        let popup_h = rows_shown as f32 * 22.0 + 8.0 + if has_doc { 54.0 } else { 0.0 };
        let mut y = state.pos.line as f32 * LINE_H - open.scroll_y + LINE_H + 2.0;
        if y + popup_h > vp_h - 4.0 {
            y = (y - LINE_H - popup_h - 2.0).max(4.0);
        }

        let mut list = div().class("completion-list");
        if state.filtered.is_empty() {
            list = list.child(div().class("completion-empty").child("No suggestions"));
        } else {
            let selected = state.selected.min(state.filtered.len() - 1);
            let start = selected
                .saturating_sub(MAX_COMPLETION_ROWS / 2)
                .min(state.filtered.len().saturating_sub(MAX_COMPLETION_ROWS));
            let end = (start + MAX_COMPLETION_ROWS).min(state.filtered.len());
            for pos_in_list in start..end {
                let item_idx = state.filtered[pos_in_list];
                let item: &CompletionItem = &state.items[item_idx];
                let active_row = pos_in_list == selected;
                let class = if active_row {
                    "completion-row active"
                } else {
                    "completion-row"
                };
                let kind = crate::services::lsp::completion_kind_label(item.kind);
                let mut row = div()
                    .id(format!("completion-row-{item_idx}"))
                    .class(class)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.accept_completion_at(item_idx, cx);
                        }),
                    );
                if !kind.is_empty() {
                    row = row.child(span().class("completion-kind").child(kind.to_string()));
                }
                row = row.child(span().class("completion-label").child(item.label.clone()));
                if !item.detail.is_empty() {
                    row = row.child(span().class("completion-detail").child(item.detail.clone()));
                }
                list = list.child(row);
            }
        }
        let mut popup = div()
            .id("completion-popup")
            .class("completion-popup")
            .left(px(x))
            .top(px(y))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(list);
        if has_doc {
            let mut doc_box = div().class("completion-doc");
            for line in doc_lines.lines().take(3) {
                doc_box = doc_box.child(div().class("completion-doc-line").child(line.to_string()));
            }
            popup = popup.child(doc_box);
        }
        Some(popup)
    }

    pub(super) fn render_hover_popup(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let hover = self.hover.clone()?;
        let idx = self.active?;
        let open = &self.docs[idx];
        let vp_w = self.geom.vp_w;
        let vp_h = self.geom.vp_h;
        let line_idx = hover.pos.line.min(open.doc.line_count().saturating_sub(1));
        let line = open.doc.line(line_idx).into_owned();
        let disp = display_col(&line, hover.pos.col);
        let x = (self.gutter_w + TEXT_PAD + disp as f32 * self.char_w - open.scroll_x)
            .clamp(4.0, (vp_w - 450.0).max(4.0));
        let mut lines: Vec<(String, bool)> = Vec::new();
        let mut in_code = false;
        for raw in hover.text.lines() {
            let trimmed = raw.trim_start();
            if trimmed.starts_with("```") {
                in_code = !in_code;
                continue;
            }
            lines.push((raw.to_string(), in_code));
            if lines.len() >= 18 {
                break;
            }
        }
        let est_h = lines.len() as f32 * 18.0 + 16.0;
        let mut y = hover.pos.line as f32 * LINE_H - open.scroll_y + LINE_H + 4.0;
        if y + est_h > vp_h - 4.0 {
            y = (y - est_h - LINE_H).max(4.0);
        }
        let mut box_el = div()
            .id("hover-popup")
            .class("hover-popup")
            .left(px(x))
            .top(px(y))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        for (text, code) in lines {
            let class = if code { "hover-code" } else { "hover-text" };
            box_el = box_el.child(div().class(class).child(if text.is_empty() {
                " ".to_string()
            } else {
                text
            }));
        }
        let _ = cx;
        Some(box_el)
    }

    pub(super) fn render_signature_popup(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let help = self.signature_help.clone()?;
        let idx = self.active?;
        let open = &self.docs[idx];
        if open.doc.path.as_ref().map(|p| Self::diag_key(p))
            != Some(Self::diag_key(&help.path))
        {
            return None;
        }
        let vp_w = self.geom.vp_w;
        let vp_h = self.geom.vp_h;
        let line_idx = help.pos.line.min(open.doc.line_count().saturating_sub(1));
        let line = open.doc.line(line_idx).into_owned();
        let disp = display_col(&line, help.pos.col);
        let x = (self.gutter_w + TEXT_PAD + disp as f32 * self.char_w - open.scroll_x)
            .clamp(4.0, (vp_w - 480.0).max(4.0));
        let sig_idx = help
            .data
            .active_signature
            .min(help.data.signatures.len().saturating_sub(1));
        let sig = &help.data.signatures[sig_idx];
        let param_idx = sig.active_parameter.unwrap_or(help.data.active_parameter);
        let param = sig.parameters.get(param_idx);
        let sig_doc = sig.documentation.as_str();
        let param_doc = param.map(|p| p.documentation.as_str()).unwrap_or("");
        let visible_sigs = help.data.signatures.len().min(4);
        let est_h = visible_sigs as f32 * 20.0
            + 16.0
            + if !sig_doc.trim().is_empty() { 38.0 } else { 0.0 }
            + if !param_doc.trim().is_empty() { 34.0 } else { 0.0 };
        let mut y = help.pos.line as f32 * LINE_H - open.scroll_y + LINE_H + 2.0;
        if y + est_h > vp_h - 4.0 {
            y = (y - est_h - LINE_H).max(4.0);
        }
        let mut popup = div()
            .id("signature-popup")
            .class("signature-popup")
            .left(px(x))
            .top(px(y))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        for (si, signature) in help.data.signatures.iter().enumerate().take(4) {
            let active = si == sig_idx;
            let class = if active {
                "signature-row active"
            } else {
                "signature-row"
            };
            let mut row = div().id(format!("signature-row-{si}")).class(class);
            if active && param.is_some_and(|p| !p.label.is_empty()) {
                let param_label = param.unwrap().label.as_str();
                let label = signature.label.as_str();
                if let Some(cut) = label.find(param_label) {
                    let prefix = &label[..cut];
                    let mid = &label[cut..cut + param_label.len()];
                    let suffix = &label[cut + param_label.len()..];
                    if !prefix.is_empty() {
                        row = row.child(
                            span().class("signature-label").child(prefix.to_string()),
                        );
                    }
                    row = row.child(
                        span()
                            .id("signature-active-param")
                            .class("signature-active-param")
                            .child(mid.to_string()),
                    );
                    if !suffix.is_empty() {
                        row = row.child(
                            span().class("signature-label").child(suffix.to_string()),
                        );
                    }
                } else {
                    row = row.child(span().class("signature-label").child(signature.label.clone()));
                }
            } else {
                row = row.child(span().class("signature-label").child(signature.label.clone()));
            }
            popup = popup.child(row);
        }
        if !sig_doc.trim().is_empty() {
            let mut doc_el = div().id("signature-doc").class("signature-doc");
            for doc_line in sig_doc.lines().take(2) {
                doc_el = doc_el.child(div().class("signature-doc-line").child(doc_line.to_string()));
            }
            popup = popup.child(doc_el);
        }
        if !param_doc.trim().is_empty() {
            let mut doc_el = div().id("signature-param-doc").class("signature-doc");
            for doc_line in param_doc.lines().take(2) {
                doc_el = doc_el.child(div().class("signature-doc-line").child(doc_line.to_string()));
            }
            popup = popup.child(doc_el);
        }
        let _ = cx;
        Some(popup)
    }

    // ---- diagnostics helpers ------------------------------------------------

    pub fn diagnostics_for(&self, path: &Path) -> Vec<Diagnostic> {
        let key = Self::diag_key(path);
        let mut out = if let Some(hit) = self.diagnostics.get(path) {
            hit.clone()
        } else {
            self.diagnostics.get(&key).cloned().unwrap_or_default()
        };
        if let Some(extra) = self.task_diagnostics.get(&key) {
            out.extend(extra.iter().cloned());
        }
        out
    }

    pub fn workspace_diagnostic_counts(&self) -> (usize, usize) {
        let mut errors = 0usize;
        let mut warnings = 0usize;
        for list in self
            .diagnostics
            .values()
            .chain(self.task_diagnostics.values())
        {
            for d in list {
                if d.is_error() {
                    errors += 1;
                } else if d.is_warning() {
                    warnings += 1;
                }
            }
        }
        (errors, warnings)
    }
}

#[derive(Default)]
struct WorkspaceEditStats {
    files: usize,
    edits: usize,
    errors: Vec<String>,
}

/// Map standard LSP/VS Code semantic token types to editor token kinds.
fn semantic_token_kind(name: &str) -> Option<TokenKind> {
    match name {
        "namespace" => Some(TokenKind::Type),
        "type" | "class" | "enum" | "interface" | "struct" | "typeParameter" => {
            Some(TokenKind::Type)
        }
        "parameter" | "variable" => Some(TokenKind::Variable),
        "property" | "label" => Some(TokenKind::Property),
        "enumMember" | "event" => Some(TokenKind::Constant),
        "function" | "method" => Some(TokenKind::Function),
        "macro" => Some(TokenKind::Macro),
        "keyword" | "modifier" => Some(TokenKind::Keyword),
        "comment" => Some(TokenKind::Comment),
        "string" | "regexp" => Some(TokenKind::String),
        "number" => Some(TokenKind::Number),
        "operator" => Some(TokenKind::Operator),
        "decorator" => Some(TokenKind::Attribute),
        _ => None,
    }
}

/// Decode normalized code lenses into line/character spans clipped to the
/// document. Lenses without a command target are ignored.
pub(super) fn parse_code_lenses(
    result: &serde_json::Value,
    doc: &TextDocument,
) -> Vec<CodeLensSpan> {
    let Some(items) = result
        .get("lenses")
        .and_then(serde_json::Value::as_array)
        .or_else(|| result.as_array())
    else {
        return Vec::new();
    };
    let line_count = doc.line_count();
    let mut lenses = Vec::with_capacity(items.len().min(1024));
    for item in items {
        if lenses.len() >= 5000 {
            break;
        }
        let Some(range) = item.get("range") else {
            continue;
        };
        let Some(start) = range.get("start") else {
            continue;
        };
        let Some(end) = range.get("end") else {
            continue;
        };
        let Some(line) = start.get("line").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let Some(character) = start
            .get("character")
            .and_then(serde_json::Value::as_u64)
        else {
            continue;
        };
        let Some(command) = item.get("command") else {
            continue;
        };
        let Some(command_id) = command
            .get("command")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let title = command
            .get("title")
            .and_then(serde_json::Value::as_str)
            .filter(|title| !title.is_empty())
            .unwrap_or(command_id)
            .to_string();
        let arguments = command
            .get("arguments")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let line = line as usize;
        if line >= line_count {
            continue;
        }
        let end_line = end
            .get("line")
            .and_then(serde_json::Value::as_u64)
            .map(|v| (v as usize).min(line_count.saturating_sub(1)))
            .unwrap_or(line);
        let end_character = end
            .get("character")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(character);
        let start_text = doc.line(line);
        let end_text = doc.line(end_line);
        let col = char_col_from_utf16(&start_text, character.min(u32::MAX as u64) as u32);
        let end_col = char_col_from_utf16(
            &end_text,
            end_character.min(u32::MAX as u64) as u32,
        );
        lenses.push(CodeLensSpan {
            line,
            col,
            end_line,
            end_col,
            title,
            command: command_id.to_string(),
            arguments,
        });
    }
    lenses.sort_by_key(|lens| (lens.line, lens.col));
    lenses
}

/// Decode normalized inlay hints (`position` in UTF-16 columns) into
/// character-column spans clipped to the document.
pub(super) fn parse_inlay_hints(
    result: &serde_json::Value,
    doc: &TextDocument,
) -> Vec<InlayHintSpan> {
    let Some(items) = result
        .get("hints")
        .and_then(serde_json::Value::as_array)
        .or_else(|| result.as_array())
    else {
        return Vec::new();
    };
    let line_count = doc.line_count();
    let mut hints = Vec::with_capacity(items.len().min(4096));
    for item in items {
        if hints.len() >= 10_000 {
            break;
        }
        let Some(position) = item.get("position") else {
            continue;
        };
        let Some(line) = position.get("line").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let Some(character) = position
            .get("character")
            .and_then(serde_json::Value::as_u64)
        else {
            continue;
        };
        let Some(label) = item.get("label").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if label.is_empty() {
            continue;
        }
        let line = line as usize;
        if line >= line_count {
            continue;
        }
        let text = doc.line(line);
        let col = char_col_from_utf16(&text, character.min(u32::MAX as u64) as u32);
        let kind = item
            .get("kind")
            .and_then(serde_json::Value::as_u64)
            .map(|v| v as u32);
        let padding_left = item
            .get("paddingLeft")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let padding_right = item
            .get("paddingRight")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let tooltip = match item.get("tooltip") {
            Some(serde_json::Value::String(text)) => text.clone(),
            Some(serde_json::Value::Object(obj)) => obj
                .get("value")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_string(),
            _ => String::new(),
        };
        hints.push(InlayHintSpan {
            line,
            col,
            label: label.to_string(),
            kind,
            padding_left,
            padding_right,
            tooltip,
        });
    }
    hints.sort_by_key(|hint| (hint.line, hint.col));
    hints
}

/// Decode normalized semantic tokens from the extension host (`line`,
/// `start`/`length` in UTF-16 units, `type` name) into byte-offset spans.
pub(super) fn parse_semantic_tokens(
    result: &serde_json::Value,
    doc: &TextDocument,
) -> Vec<SemanticTokenSpan> {
    let Some(items) = result
        .get("tokens")
        .and_then(serde_json::Value::as_array)
        .or_else(|| result.as_array())
    else {
        return Vec::new();
    };
    let line_count = doc.line_count();
    let mut spans = Vec::with_capacity(items.len().min(4096));
    for item in items {
        if spans.len() >= 100_000 {
            break;
        }
        let Some(line) = item.get("line").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let Some(start16) = item.get("start").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let Some(length16) = item.get("length").and_then(serde_json::Value::as_u64) else {
            continue;
        };
        let Some(type_name) = item
            .get("type")
            .or_else(|| item.get("tokenType"))
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        if length16 == 0 {
            continue;
        }
        let Some(kind) = semantic_token_kind(type_name) else {
            continue;
        };
        let line = line as usize;
        if line >= line_count {
            continue;
        }
        let text = doc.line(line);
        let start_col = char_col_from_utf16(&text, start16.min(u32::MAX as u64) as u32);
        let end16 = start16
            .saturating_add(length16)
            .min(u32::MAX as u64) as u32;
        let end_col = char_col_from_utf16(&text, end16);
        if end_col <= start_col {
            continue;
        }
        let start = byte_of_col(&text, start_col);
        let end = byte_of_col(&text, end_col);
        if end > start {
            spans.push(SemanticTokenSpan {
                line,
                start,
                end,
                kind,
            });
        }
    }
    spans.sort_by_key(|span| (span.line, span.start));
    spans
}

/// Apply LSP TextEdits to a document: convert UTF-16 ranges against the
/// original text first, then apply bottom-up so earlier edits do not shift
/// later ranges.
fn apply_edits_to_doc(doc: &mut TextDocument, edits: &[TextEdit]) {
    let line_count = doc.line_count();
    let mut converted: Vec<(Position, Position, String)> = Vec::with_capacity(edits.len());
    for edit in edits {
        let sl = (edit.range.start.line as usize).min(line_count.saturating_sub(1));
        let el = (edit.range.end.line as usize).min(line_count.saturating_sub(1));
        let start_line = doc.line(sl).into_owned();
        let end_line = doc.line(el).into_owned();
        let sc = char_col_from_utf16(&start_line, edit.range.start.character);
        let ec = char_col_from_utf16(&end_line, edit.range.end.character);
        converted.push((
            Position::new(sl, sc),
            Position::new(el, ec),
            edit.new_text.clone(),
        ));
    }
    converted.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (start, end, text) in converted {
        doc.apply_edit(start, end, &text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_code_lenses_and_commands() {
        let doc = TextDocument::from_text(None, "a😀bc\nsecond\n");
        let result = json!({
            "lenses": [
                {
                    "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 4}},
                    "command": {"title": "Run", "command": "lens.run", "arguments": [1, "x"]}
                },
                {
                    "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}},
                    "command": {"command": "lens.fallback"}
                },
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}},
                {"range": {"start": {"line": 9, "character": 0}, "end": {"line": 9, "character": 1}},
                 "command": {"title": "Out", "command": "lens.out"}}
            ]
        });
        let lenses = parse_code_lenses(&result, &doc);
        assert_eq!(lenses.len(), 2);
        assert_eq!(lenses[0].line, 0);
        assert_eq!(lenses[0].col, 2);
        assert_eq!(lenses[0].end_line, 0);
        assert_eq!(lenses[0].end_col, 3);
        assert_eq!(lenses[0].title, "Run");
        assert_eq!(lenses[0].command, "lens.run");
        assert_eq!(lenses[0].arguments, vec![json!(1), json!("x")]);
        assert_eq!(lenses[1].line, 1);
        assert_eq!(lenses[1].title, "lens.fallback");
        assert!(parse_code_lenses(&json!(null), &doc).is_empty());
    }

    #[test]
    fn parses_inlay_hints_with_utf16_positions() {
        let doc = TextDocument::from_text(None, "a😀bc\nsecond\n");
        let result = json!({
            "hints": [
                {"position": {"line": 0, "character": 3}, "label": ": i32", "kind": 1, "paddingLeft": true, "tooltip": "Type"},
                {"position": {"line": 1, "character": 2}, "label": "name: &str", "kind": 2, "paddingRight": true},
                {"position": {"line": 9, "character": 0}, "label": ": ignored"},
                {"position": {"line": 0, "character": 0}, "label": ""}
            ]
        });
        let hints = parse_inlay_hints(&result, &doc);
        assert_eq!(hints.len(), 2);
        assert_eq!(
            hints[0],
            InlayHintSpan {
                line: 0,
                col: 2,
                label: ": i32".into(),
                kind: Some(1),
                padding_left: true,
                padding_right: false,
                tooltip: "Type".into(),
            }
        );
        assert_eq!(hints[1].line, 1);
        assert_eq!(hints[1].col, 2);
        assert_eq!(hints[1].label, "name: &str");
        assert_eq!(hints[1].kind, Some(2));
        assert!(hints[1].padding_right);
        assert!(parse_inlay_hints(&json!(null), &doc).is_empty());
    }

    #[test]
    fn parses_semantic_tokens_with_utf16_offsets() {
        let doc = TextDocument::from_text(None, "a😀bc\nsecond\n");
        let result = json!({
            "tokens": [
                {"line": 0, "start": 1, "length": 2, "type": "variable", "modifiers": []},
                {"line": 0, "start": 3, "length": 1, "type": "function", "modifiers": []},
                {"line": 0, "start": 0, "length": 1, "type": "unknownType", "modifiers": []},
                {"line": 1, "start": 0, "length": 6, "type": "keyword", "modifiers": []},
                {"line": 99, "start": 0, "length": 1, "type": "variable", "modifiers": []}
            ]
        });
        let spans = parse_semantic_tokens(&result, &doc);
        assert_eq!(spans.len(), 3);
        assert_eq!(
            spans[0],
            SemanticTokenSpan {
                line: 0,
                start: 1,
                end: 5,
                kind: TokenKind::Variable,
            }
        );
        assert_eq!(
            spans[1],
            SemanticTokenSpan {
                line: 0,
                start: 5,
                end: 6,
                kind: TokenKind::Function,
            }
        );
        assert_eq!(
            spans[2],
            SemanticTokenSpan {
                line: 1,
                start: 0,
                end: 6,
                kind: TokenKind::Keyword,
            }
        );
    }
}
