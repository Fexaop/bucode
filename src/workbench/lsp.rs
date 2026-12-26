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
    Position, TextDocument, char_col_from_utf16, display_col, utf16_col,
};
use crate::model::syntax::Language;
use crate::services::lsp::{
    CompletionItem, Diagnostic, LspCallback, LspClient, LspEvent, LspRequestTag, ServerSpec,
    TextEdit, WorkspaceEditFile, command_available, parse_code_actions, parse_completion,
    parse_hover, parse_locations, parse_prepare_rename, parse_symbols, parse_text_edits,
    parse_workspace_edit, uri_from_path,
};

use super::{
    CompletionState, HoverState, LINE_H, Overlay, PaletteMode, RenameState, TEXT_PAD, Workbench,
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

    // ---- extension language-provider fallback ------------------------------

    fn ext_snapshot_params(&self, idx: Option<usize>, params: serde_json::Value) -> Option<serde_json::Value> {
        let mut map = match idx {
            Some(idx) => {
                let open = self.docs.get(idx)?;
                let path = open.doc.path.as_ref()?;
                let mut map = serde_json::Map::new();
                map.insert("path".into(), json!(path.to_string_lossy()));
                map.insert(
                    "languageId".into(),
                    json!(open.doc.language.lsp_id().unwrap_or("plaintext")),
                );
                map.insert("text".into(), json!(open.doc.text()));
                map.insert("version".into(), json!(open.doc.version));
                map
            }
            None => {
                let mut map = serde_json::Map::new();
                map.insert("path".into(), json!(""));
                map.insert("languageId".into(), json!("plaintext"));
                map.insert("text".into(), json!(""));
                map.insert("version".into(), json!(1));
                map
            }
        };
        if let Some(extra) = params.as_object() {
            for (key, value) in extra {
                map.insert(key.clone(), value.clone());
            }
        }
        Some(serde_json::Value::Object(map))
    }

    fn send_ext_provider(
        &mut self,
        params: serde_json::Value,
        kind: &str,
        tag: LspRequestTag,
        lang: Option<Language>,
    ) -> bool {
        if !self.exthost_ready {
            return false;
        }
        let Some(host) = self.exthost.clone() else {
            return false;
        };
        self.ext_request_counter += 1;
        let id = self.ext_request_counter;
        if host.provide(kind, params, id) {
            self.ext_provider_pending.insert(id, (tag, lang));
            true
        } else {
            false
        }
    }

    fn start_ext_provider(
        &mut self,
        idx: usize,
        kind: &str,
        params: serde_json::Value,
        tag: LspRequestTag,
        lang: Option<Language>,
    ) -> bool {
        let Some(params) = self.ext_snapshot_params(Some(idx), params) else {
            return false;
        };
        self.send_ext_provider(params, kind, tag, lang)
    }

    pub(super) fn on_ext_provider_result(
        &mut self,
        request_id: i64,
        handled: bool,
        result: Result<serde_json::Value, String>,
    ) {
        let Some((tag, lang)) = self.ext_provider_pending.remove(&request_id) else {
            return;
        };
        if handled {
            self.on_lsp_response(tag, result);
            return;
        }
        if let LspRequestTag::Formatting {
            save_after: true, ..
        } = tag
        {
            // No formatting provider (LSP or extension): behave as if an
            // empty edit list arrived so format-on-save still saves.
            self.on_lsp_response(tag, Ok(json!([])));
            return;
        }
        let message = match &tag {
            LspRequestTag::WorkspaceSymbol { .. } => {
                "No language server for workspace symbols".to_string()
            }
            _ => match lang {
                Some(lang) => format!("No language server for {}", lang.name()),
                None => "No language server".to_string(),
            },
        };
        self.status_message = Some(message);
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
            .rename
            .as_ref()
            .is_some_and(|r| Self::diag_key(&r.path) == key)
        {
            self.rename = None;
        }
    }

    /// Send accumulated incremental changes for every open document to its
    /// language server. Non-blocking (channel sends only).
    pub(super) fn lsp_sync_changes(&mut self) {
        for idx in 0..self.docs.len() {
            if !self.docs[idx].doc.has_changes() {
                continue;
            }
            let changes = self.docs[idx].doc.take_changes();
            if changes.is_empty() {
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
            let content_changes: Vec<serde_json::Value> = changes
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
            client.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": open.doc.version },
                    "contentChanges": content_changes,
                }),
            );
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
        self.rename = None;
        self.references.clear();
        self.code_actions.clear();
        self.workspace_symbols.clear();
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
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/definition",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                }),
                LspRequestTag::Definition { path, pos },
            );
            return;
        }
        if self.start_ext_provider(
            idx,
            "definition",
            json!({ "position": { "line": pos.line, "character": character } }),
            LspRequestTag::Definition { path, pos },
            Some(lang),
        ) {
            return;
        }
        self.status_message = Some(format!("No language server for {}", lang.name()));
    }

    pub(super) fn lsp_trigger_completion(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            self.completion = None;
            client.request(
                "textDocument/completion",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                }),
                LspRequestTag::Completion { path, pos },
            );
            return;
        }
        if self.start_ext_provider(
            idx,
            "completion",
            json!({
                "position": { "line": pos.line, "character": character },
                "context": { "triggerKind": 1 },
            }),
            LspRequestTag::Completion { path, pos },
            Some(lang),
        ) {
            self.completion = None;
            return;
        }
        self.status_message = Some(format!("No language server for {}", lang.name()));
    }

    pub(super) fn lsp_request_hover(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/hover",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                }),
                LspRequestTag::Hover { path, pos },
            );
            return;
        }
        if self.start_ext_provider(
            idx,
            "hover",
            json!({ "position": { "line": pos.line, "character": character } }),
            LspRequestTag::Hover { path, pos },
            Some(lang),
        ) {
            return;
        }
        self.status_message = Some(format!("No language server for {}", lang.name()));
    }

    pub(super) fn lsp_request_formatting_for(
        &mut self,
        idx: usize,
        path: PathBuf,
        save_after: bool,
    ) -> bool {
        let Some(open) = self.docs.get(idx) else {
            return false;
        };
        let lang = open.doc.language;
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/formatting",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "options": { "tabSize": 4, "insertSpaces": true },
                }),
                LspRequestTag::Formatting { path, save_after },
            );
            return true;
        }
        self.start_ext_provider(
            idx,
            "formatting",
            json!({ "options": { "tabSize": 4, "insertSpaces": true } }),
            LspRequestTag::Formatting { path, save_after },
            Some(lang),
        )
    }

    pub(super) fn lsp_request_symbols(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, _)) = self.active_doc_lsp_target() else {
            return;
        };
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/documentSymbol",
                json!({ "textDocument": { "uri": uri_from_path(&path) } }),
                LspRequestTag::DocumentSymbol { path },
            );
            return;
        }
        if self.start_ext_provider(
            idx,
            "documentSymbol",
            json!({}),
            LspRequestTag::DocumentSymbol { path },
            Some(lang),
        ) {
            return;
        }
        self.status_message = Some(format!("No language server for {}", lang.name()));
    }

    pub(super) fn lsp_format_document(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, _)) = self.active_doc_lsp_target() else {
            return;
        };
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/formatting",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "options": { "tabSize": 4, "insertSpaces": true },
                }),
                LspRequestTag::Formatting {
                    path,
                    save_after: false,
                },
            );
            return;
        }
        if self.start_ext_provider(
            idx,
            "formatting",
            json!({ "options": { "tabSize": 4, "insertSpaces": true } }),
            LspRequestTag::Formatting {
                path,
                save_after: false,
            },
            Some(lang),
        ) {
            return;
        }
        self.status_message = Some(format!("No language server for {}", lang.name()));
    }

    fn word_range_at(&self, idx: usize, pos: Position) -> Option<(Position, Position)> {
        let open = self.docs.get(idx)?;
        if pos.line >= open.doc.line_count() {
            return None;
        }
        let line = open.doc.line(pos.line).into_owned();
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            return None;
        }
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let mut col = pos.col.min(chars.len());
        if col == chars.len() || !is_word(chars[col]) {
            if col > 0 && is_word(chars[col - 1]) {
                col -= 1;
            } else {
                return None;
            }
        }
        let mut start = col;
        while start > 0 && is_word(chars[start - 1]) {
            start -= 1;
        }
        let mut end = col + 1;
        while end < chars.len() && is_word(chars[end]) {
            end += 1;
        }
        Some((Position::new(pos.line, start), Position::new(pos.line, end)))
    }

    pub(super) fn lsp_prepare_rename(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            self.status_message = Some("No active editor".into());
            return;
        };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/prepareRename",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                }),
                LspRequestTag::PrepareRename { path, pos },
            );
            return;
        }
        if self.start_ext_provider(
            idx,
            "prepareRename",
            json!({ "position": { "line": pos.line, "character": character } }),
            LspRequestTag::PrepareRename { path, pos },
            Some(lang),
        ) {
            return;
        }
        self.status_message = Some(format!("No language server for {}", lang.name()));
    }

    pub(super) fn rename_key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) {
        if self.rename.is_none() {
            return;
        }
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers.clone();
        match key {
            "Escape" => {
                self.rename = None;
                self.status_message = Some("Rename cancelled".into());
            }
            "Return" | "KP_Enter" => {
                self.submit_rename(cx);
                cx.notify();
                return;
            }
            "BackSpace" => {
                if let Some(state) = self.rename.as_mut() {
                    if state.select_all {
                        state.value.clear();
                        state.select_all = false;
                    } else {
                        state.value.pop();
                    }
                }
            }
            "space" if !mods.control && !mods.alt => {
                if let Some(state) = self.rename.as_mut() {
                    if state.select_all {
                        state.value.clear();
                        state.select_all = false;
                    }
                    state.value.push(' ');
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            if let Some(state) = self.rename.as_mut() {
                                if state.select_all {
                                    state.value.clear();
                                    state.select_all = false;
                                }
                                state.value.push_str(ch);
                            }
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    fn submit_rename(&mut self, _cx: &mut Context<Self>) {
        let Some(state) = self.rename.take() else {
            return;
        };
        let new_name = state.value.trim().to_string();
        if new_name.is_empty() {
            self.status_message = Some("Rename cancelled".into());
            return;
        }
        if new_name == state.original {
            self.status_message = Some("Name unchanged".into());
            return;
        }
        let doc_idx = self.docs.iter().position(|o| {
            o.doc
                .path
                .as_ref()
                .is_some_and(|p| Self::diag_key(p) == Self::diag_key(&state.path))
        });
        let client = doc_idx
            .and_then(|idx| self.lsp_clients.get(&self.docs[idx].doc.language))
            .cloned()
            .or_else(|| self.lsp_clients.values().next().cloned());
        if let Some(client) = client {
            client.request(
                "textDocument/rename",
                json!({
                    "textDocument": { "uri": uri_from_path(&state.path) },
                    "position": { "line": state.lsp_line, "character": state.lsp_character },
                    "newName": new_name,
                }),
                LspRequestTag::Rename {
                    path: state.path.clone(),
                    pos: Position::new(state.lsp_line as usize, 0),
                    new_name: new_name.clone(),
                },
            );
            self.status_message = Some("Renaming...".into());
            return;
        }
        if let Some(idx) = doc_idx {
            let lang = self.docs[idx].doc.language;
            if self.start_ext_provider(
                idx,
                "rename",
                json!({
                    "position": { "line": state.lsp_line, "character": state.lsp_character },
                    "newName": new_name,
                }),
                LspRequestTag::Rename {
                    path: state.path.clone(),
                    pos: Position::new(state.lsp_line as usize, 0),
                    new_name: new_name.clone(),
                },
                Some(lang),
            ) {
                self.status_message = Some("Renaming...".into());
                return;
            }
        }
        self.status_message = Some("No language server for rename".into());
    }

    pub(super) fn lsp_find_references(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                    "context": { "includeDeclaration": true },
                }),
                LspRequestTag::References { path, pos },
            );
            return;
        }
        if self.start_ext_provider(
            idx,
            "references",
            json!({
                "position": { "line": pos.line, "character": character },
                "context": { "includeDeclaration": true },
            }),
            LspRequestTag::References { path, pos },
            Some(lang),
        ) {
            return;
        }
        self.status_message = Some(format!("No language server for {}", lang.name()));
    }

    pub(super) fn lsp_code_actions(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let (start, end) = self.docs[idx].doc.selected_range().unwrap_or((pos, pos));
        let line_count = self.docs[idx].doc.line_count();
        let start_line_text = self.docs[idx]
            .doc
            .line(start.line.min(line_count.saturating_sub(1)))
            .into_owned();
        let end_line_text = self.docs[idx]
            .doc
            .line(end.line.min(line_count.saturating_sub(1)))
            .into_owned();
        let range = json!({
            "start": { "line": start.line, "character": utf16_col(&start_line_text, start.col) },
            "end": { "line": end.line, "character": utf16_col(&end_line_text, end.col) },
        });
        let diags = self.diagnostics_for(&path);
        let relevant: Vec<serde_json::Value> = diags
            .iter()
            .filter(|d| {
                d.range.end.line >= start.line as u32 && d.range.start.line <= end.line as u32
            })
            .map(|d| {
                let mut obj = json!({
                    "range": d.range,
                    "severity": d.severity_code(),
                    "message": d.message,
                });
                if let Some(source) = &d.source {
                    obj["source"] = json!(source);
                }
                if let Some(code) = &d.code {
                    obj["code"] = code.clone();
                }
                obj
            })
            .collect();
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/codeAction",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "range": range,
                    "context": { "diagnostics": relevant, "triggerKind": 1 },
                }),
                LspRequestTag::CodeAction { path },
            );
            return;
        }
        if self.start_ext_provider(
            idx,
            "codeAction",
            json!({
                "range": range,
                "context": { "diagnostics": relevant, "triggerKind": 1 },
            }),
            LspRequestTag::CodeAction { path },
            Some(lang),
        ) {
            return;
        }
        self.status_message = Some(format!("No language server for {}", lang.name()));
    }

    pub(super) fn apply_code_action(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(action) = self.code_actions.get(idx).cloned() else {
            return;
        };
        let title = action.title.clone();
        let mut applied = 0usize;
        if !action.edit.is_empty() {
            applied = self.apply_workspace_edit(&action.edit);
        }
        if let Some(command) = action.command {
            if let Some(client) = self.any_lsp_client() {
                client.request(
                    "workspace/executeCommand",
                    json!({ "command": command, "arguments": action.command_args }),
                    LspRequestTag::ExecuteCommand {
                        title: title.clone(),
                    },
                );
                if applied == 0 {
                    self.status_message = Some(format!("Running: {title}"));
                }
                return;
            }
            if self.exthost_ready && self.exthost.is_some() {
                self.run_extension_command_with_args(&command, action.command_args, cx);
                if applied == 0 {
                    self.status_message = Some(format!("Running: {title}"));
                }
                return;
            }
        }
        self.status_message = Some(if applied > 0 {
            format!(
                "Applied: {} ({} edit{})",
                title,
                applied,
                if applied == 1 { "" } else { "s" }
            )
        } else {
            format!("Applied: {title}")
        });
    }

    pub(super) fn lsp_open_workspace_symbols(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        self.workspace_symbols.clear();
        self.open_palette(PaletteMode::WorkspaceSymbols);
        self.lsp_request_workspace_symbols(String::new(), cx);
    }

    pub(super) fn lsp_request_workspace_symbols(&mut self, query: String, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        if let Some(client) = self.any_lsp_client() {
            client.request(
                "workspace/symbol",
                json!({ "query": query }),
                LspRequestTag::WorkspaceSymbol { query },
            );
            return;
        }
        let idx = self
            .active
            .or_else(|| self.docs.iter().position(|o| o.doc.path.is_some()));
        if let Some(params) =
            self.ext_snapshot_params(idx, json!({ "query": query }))
        {
            let lang = idx.and_then(|i| self.docs.get(i).map(|o| o.doc.language));
            if self.send_ext_provider(
                params,
                "workspaceSymbol",
                LspRequestTag::WorkspaceSymbol { query },
                lang,
            ) {
                return;
            }
        }
        self.status_message = Some("No language server for workspace symbols".into());
    }

    fn any_lsp_client(&self) -> Option<LspClient> {
        self.active_doc()
            .map(|o| o.doc.language)
            .and_then(|l| self.lsp_clients.get(&l))
            .or_else(|| self.lsp_clients.values().next())
            .cloned()
    }

    fn apply_workspace_edit(&mut self, files: &[WorkspaceEditFile]) -> usize {
        fn apply_to_doc(doc: &mut TextDocument, edits: &[TextEdit]) -> usize {
            let line_count = doc.line_count();
            if line_count == 0 {
                return 0;
            }
            let mut converted: Vec<(Position, Position, String)> = Vec::with_capacity(edits.len());
            for edit in edits {
                let sl = (edit.range.start.line as usize).min(line_count - 1);
                let el = (edit.range.end.line as usize).min(line_count - 1);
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
            let count = converted.len();
            for (start, end, text) in converted {
                doc.apply_edit(start, end, &text);
            }
            count
        }
        let mut applied = 0usize;
        for file in files {
            let key = Self::diag_key(&file.path);
            if let Some(idx) = self.docs.iter().position(|o| {
                o.doc
                    .path
                    .as_ref()
                    .is_some_and(|p| Self::diag_key(p) == key)
            }) {
                applied += apply_to_doc(&mut self.docs[idx].doc, &file.edits);
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&file.path) {
                let mut doc = TextDocument::from_text(Some(file.path.clone()), &text);
                let n = apply_to_doc(&mut doc, &file.edits);
                if n > 0 {
                    if let Err(e) = doc.save() {
                        self.status_message = Some(format!("Rename save failed: {e}"));
                    } else {
                        applied += n;
                    }
                }
            }
        }
        self.ensure_cursor_visible();
        applied
    }

    fn on_lsp_response(&mut self, tag: LspRequestTag, result: Result<serde_json::Value, String>) {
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
                if items.is_empty() {
                    self.status_message = Some("No suggestions".into());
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
                        self.apply_formatting_edits(&path, &edits);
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
            LspRequestTag::PrepareRename { path, pos } => {
                let active_matches = self
                    .active_doc()
                    .and_then(|o| o.doc.path.as_ref())
                    .is_some_and(|p| Self::diag_key(p) == Self::diag_key(&path));
                if !active_matches {
                    return;
                }
                let Some(idx) = self.active else { return };
                let prep = match &result {
                    Ok(value) => match parse_prepare_rename(value) {
                        Some(prep) => prep,
                        None => {
                            self.status_message = Some("Rename is not available here".into());
                            return;
                        }
                    },
                    Err(e) => {
                        self.status_message = Some(format!("Rename failed: {e}"));
                        return;
                    }
                };
                let line_count = self.docs[idx].doc.line_count();
                let line = (prep.range.start.line as usize).min(line_count.saturating_sub(1));
                let (line_text, cursor_line_text, slice_text) = {
                    let doc = &self.docs[idx].doc;
                    let line_text = doc.line(line).into_owned();
                    let cur_line = pos.line.min(line_count.saturating_sub(1));
                    let cursor_line_text = doc.line(cur_line).into_owned();
                    let start_col = char_col_from_utf16(&line_text, prep.range.start.character);
                    let end_col = if prep.range.end.line as usize == line {
                        char_col_from_utf16(&line_text, prep.range.end.character).max(start_col)
                    } else {
                        line_text.chars().count()
                    };
                    let slice_text: String = line_text
                        .chars()
                        .skip(start_col)
                        .take(end_col.saturating_sub(start_col))
                        .collect();
                    (line_text, cursor_line_text, slice_text)
                };
                let start_col = char_col_from_utf16(&line_text, prep.range.start.character);
                let end_col = if prep.range.end.line as usize == line {
                    char_col_from_utf16(&line_text, prep.range.end.character).max(start_col)
                } else {
                    line_text.chars().count()
                };
                let mut original = prep.placeholder.unwrap_or_default();
                if original.is_empty() {
                    original = if !slice_text.is_empty() {
                        slice_text
                    } else {
                        self.word_range_at(idx, pos)
                            .map(|(s, e)| self.docs[idx].doc.slice(s, e))
                            .unwrap_or_default()
                    };
                }
                let lsp_character = utf16_col(&cursor_line_text, pos.col);
                self.rename = Some(RenameState {
                    path: path.clone(),
                    line,
                    start_col,
                    end_col,
                    lsp_line: pos.line as u32,
                    lsp_character,
                    value: original.clone(),
                    original,
                    select_all: true,
                });
                self.completion = None;
                self.hover = None;
                self.focus = super::FocusArea::Editor;
                self.status_message =
                    Some("Type the new name and press Enter (Esc to cancel)".into());
            }
            LspRequestTag::Rename {
                path: _,
                pos: _,
                new_name,
            } => match result {
                Ok(value) => {
                    let files = parse_workspace_edit(&value);
                    if files.is_empty() {
                        self.status_message = Some("No changes applied".into());
                    } else {
                        let applied = self.apply_workspace_edit(&files);
                        self.status_message = Some(format!(
                            "Renamed {} occurrence{} to {}",
                            applied,
                            if applied == 1 { "" } else { "s" },
                            new_name
                        ));
                    }
                }
                Err(e) => {
                    self.status_message = Some(format!("Rename failed: {e}"));
                }
            },
            LspRequestTag::References { .. } => {
                let Ok(value) = result else {
                    self.status_message = Some("References request failed".into());
                    return;
                };
                let locations = parse_locations(&value);
                if locations.is_empty() {
                    self.status_message = Some("No references found".into());
                    return;
                }
                let count = locations.len();
                self.references = locations;
                self.open_palette(PaletteMode::References);
                self.status_message = Some(format!(
                    "{count} reference{}",
                    if count == 1 { "" } else { "s" }
                ));
            }
            LspRequestTag::CodeAction { path: _ } => {
                let Ok(value) = result else {
                    self.status_message = Some("Code actions request failed".into());
                    return;
                };
                let actions = parse_code_actions(&value);
                if actions.is_empty() {
                    self.status_message = Some("No code actions available".into());
                    return;
                }
                self.code_actions = actions;
                self.open_palette(PaletteMode::CodeActions);
            }
            LspRequestTag::WorkspaceSymbol { query } => {
                let Ok(value) = result else {
                    self.status_message = Some("Workspace symbols request failed".into());
                    return;
                };
                let current = match &self.overlay {
                    Overlay::Palette(s) if s.mode == PaletteMode::WorkspaceSymbols => {
                        Some(s.query.clone())
                    }
                    _ => None,
                };
                if current.as_deref() != Some(query.as_str()) {
                    return;
                }
                self.workspace_symbols = parse_symbols(&value, None);
                self.refresh_palette();
                if self.workspace_symbols.is_empty() {
                    self.status_message = Some("No symbols found".into());
                } else {
                    self.status_message = None;
                }
            }
            LspRequestTag::ExecuteCommand { title } => match result {
                Ok(_) => self.status_message = Some(format!("Applied: {title}")),
                Err(e) => self.status_message = Some(format!("Command failed: {e}")),
            },
        }
    }

    fn apply_formatting_edits(&mut self, path: &Path, edits: &[crate::services::lsp::TextEdit]) {
        let key = Self::diag_key(path);
        let Some(idx) = self
            .docs
            .iter()
            .position(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
        else {
            return;
        };
        // Convert UTF-16 ranges to character positions against the document
        // before applying anything, then apply bottom-up.
        let mut converted: Vec<(Position, Position, String)> = Vec::with_capacity(edits.len());
        {
            let doc = &self.docs[idx].doc;
            let line_count = doc.line_count();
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
        }
        converted.sort_by(|a, b| b.0.cmp(&a.0));
        for (start, end, text) in converted {
            self.docs[idx].doc.apply_edit(start, end, &text);
        }
        self.ensure_cursor_visible();
        self.status_message = Some("Formatted document".into());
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
            .css("left", format!("{x:.1}px"))
            .css("top", format!("{y:.1}px"))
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
            .css("left", format!("{x:.1}px"))
            .css("top", format!("{y:.1}px"))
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

    // ---- diagnostics helpers ------------------------------------------------

    pub fn diagnostics_for(&self, path: &Path) -> Vec<Diagnostic> {
        self.diagnostics
            .get(&Self::diag_key(path))
            .cloned()
            .unwrap_or_default()
    }

    pub fn workspace_diagnostic_counts(&self) -> (usize, usize) {
        let mut errors = 0usize;
        let mut warnings = 0usize;
        for list in self.diagnostics.values() {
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
