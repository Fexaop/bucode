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
    CompletionItem, Diagnostic, LspCallback, LspClient, LspEvent, LspPosition, LspRange,
    LspRequestTag, ServerSpec, TextEdit, WorkspaceEdit, command_available, parse_code_actions,
    parse_code_lenses, parse_color_informations, parse_color_presentations, parse_completion,
    parse_document_highlights, parse_document_links, parse_folding_ranges, parse_hover,
    parse_inlay_hints, parse_locations, parse_selection_ranges, parse_signature_help,
    parse_symbols, parse_text_edits, parse_workspace_edit, uri_from_path,
};

use super::{
    CompletionState, HoverState, LINE_H, SelectionChainState, SelectionDirection,
    SelectionPendingState, TEXT_PAD, Workbench, merge_fold_ranges,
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

fn selection_range_positions(doc: &TextDocument, range: LspRange) -> (Position, Position) {
    let max_line = doc.line_count().saturating_sub(1);
    let start_line = (range.start.line as usize).min(max_line);
    let end_line = (range.end.line as usize).min(max_line);
    let start_text = doc.line(start_line);
    let end_text = doc.line(end_line);
    let start = Position::new(
        start_line,
        char_col_from_utf16(&start_text, range.start.character),
    );
    let end = Position::new(
        end_line,
        char_col_from_utf16(&end_text, range.end.character),
    );
    if start <= end {
        (start, end)
    } else {
        (end, start)
    }
}

fn range_strictly_contains(outer: (Position, Position), inner: (Position, Position)) -> bool {
    outer != inner && outer.0 <= inner.0 && inner.1 <= outer.1
}

fn sort_selection_chain(chain: &mut Vec<LspRange>) {
    chain.sort_by(|a, b| {
        b.start
            .line
            .cmp(&a.start.line)
            .then_with(|| b.start.character.cmp(&a.start.character))
            .then_with(|| a.end.line.cmp(&b.end.line))
            .then_with(|| a.end.character.cmp(&b.end.character))
    });
    chain.dedup();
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
        if self
            .inlay_requested
            .as_ref()
            .is_some_and(|(p, _)| *p == key)
        {
            self.inlay_requested = None;
        }
        if self
            .highlight_requested
            .as_ref()
            .is_some_and(|(p, _, _)| *p == key)
        {
            self.highlight_requested = None;
        }
        if self
            .link_requested
            .as_ref()
            .is_some_and(|(p, _)| *p == key)
        {
            self.link_requested = None;
        }
        if self
            .code_lens_requested
            .as_ref()
            .is_some_and(|(p, _)| *p == key)
        {
            self.code_lens_requested = None;
        }
        if self
            .on_type_pending
            .as_ref()
            .is_some_and(|(p, _, _)| Self::diag_key(p) == key)
        {
            self.on_type_pending = None;
        }
        if self
            .fold_ranges_requested
            .as_ref()
            .is_some_and(|(p, _)| *p == key)
        {
            self.fold_ranges_requested = None;
        }
        if self
            .color_requested
            .as_ref()
            .is_some_and(|(p, _)| *p == key)
        {
            self.color_requested = None;
        }
        if self
            .selection_chain
            .as_ref()
            .is_some_and(|s| s.path_key == key)
        {
            self.selection_chain = None;
        }
        if self
            .selection_pending
            .as_ref()
            .is_some_and(|p| p.path_key == key)
        {
            self.selection_pending = None;
        }
        if let Some(open) = self
            .docs
            .iter_mut()
            .find(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
        {
            open.inlay_hints.clear();
            open.color_infos.clear();
            open.provider_fold_ranges.clear();
            open.provider_fold_ranges_version = None;
            open.doc_highlights.clear();
            open.doc_links.clear();
            open.code_lenses.clear();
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
        self.inlay_requested = None;
        self.highlight_requested = None;
        self.link_requested = None;
        self.code_lens_requested = None;
        self.on_type_pending = None;
        self.fold_ranges_requested = None;
        self.color_requested = None;
        self.selection_chain = None;
        self.selection_pending = None;
        for open in &mut self.docs {
            open.inlay_hints.clear();
            open.color_infos.clear();
            open.provider_fold_ranges.clear();
            open.provider_fold_ranges_version = None;
            open.doc_highlights.clear();
            open.doc_links.clear();
            open.code_lenses.clear();
        }
        self.references.clear();
        self.code_actions.clear();
        self.rename_target = None;
    }

    /// Request document-scoped language features (inlay hints, highlights,
    /// links, code lenses) when the active document opens/changes/moves, and
    /// flush a pending on-type formatting trigger. Called once per frame after
    /// LSP services and extension documents are synced; responses populate
    /// per-document state and trigger a redraw.
    pub(super) fn poll_language_features(&mut self) {
        let Some(idx) = self.active else { return };
        let Some(path) = self.docs[idx].doc.path.clone() else {
            self.on_type_pending = None;
            return;
        };
        let version = self.docs[idx].doc.version;
        let lang = self.docs[idx].doc.language;
        let key = Self::diag_key(&path);

        // Inlay hints: document-scoped, version keyed.
        if !self
            .inlay_requested
            .as_ref()
            .is_some_and(|(p, v)| *p == key && *v == version)
        {
            self.docs[idx].inlay_hints.clear();
            let line_count = self.docs[idx].doc.line_count();
            let last_line = line_count.saturating_sub(1);
            let last_line_len = self.docs[idx].doc.line_len(last_line);
            let last_line_text = self.docs[idx].doc.line(last_line).into_owned();
            let last_character = utf16_col(&last_line_text, last_line_len);
            let tag = LspRequestTag::InlayHints {
                path: path.clone(),
                version,
            };
            let sent = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
                client.request(
                    "textDocument/inlayHint",
                    json!({
                        "textDocument": { "uri": uri_from_path(&path) },
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": last_line, "character": last_character },
                        },
                    }),
                    tag,
                );
                true
            } else {
                self.send_ext_language_request(
                    "inlayHints",
                    &path,
                    lang.lsp_id().unwrap_or("plaintext"),
                    0,
                    0,
                    Some((last_line as u32, last_character)),
                    json!({}),
                    tag,
                )
            };
            if sent {
                self.inlay_requested = Some((key.clone(), version));
            }
        }

        // Document highlights: cursor + version keyed.
        let cursor = self.docs[idx].doc.cursor();
        if !self
            .highlight_requested
            .as_ref()
            .is_some_and(|(p, v, c)| *p == key && *v == version && *c == cursor)
        {
            self.docs[idx].doc_highlights.clear();
            let line_text = self.docs[idx].doc.line(cursor.line).into_owned();
            let character = utf16_col(&line_text, cursor.col);
            let tag = LspRequestTag::DocumentHighlight {
                path: path.clone(),
                version,
                pos: cursor,
            };
            let sent = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
                client.request(
                    "textDocument/documentHighlight",
                    json!({
                        "textDocument": { "uri": uri_from_path(&path) },
                        "position": { "line": cursor.line, "character": character },
                    }),
                    tag,
                );
                true
            } else {
                self.send_ext_language_request(
                    "documentHighlight",
                    &path,
                    lang.lsp_id().unwrap_or("plaintext"),
                    cursor.line as u32,
                    character,
                    None,
                    json!({}),
                    tag,
                )
            };
            if sent {
                self.highlight_requested = Some((key.clone(), version, cursor));
            }
        }

        // Document links: document-scoped, version keyed.
        if !self
            .link_requested
            .as_ref()
            .is_some_and(|(p, v)| *p == key && *v == version)
        {
            self.docs[idx].doc_links.clear();
            let tag = LspRequestTag::DocumentLink {
                path: path.clone(),
                version,
            };
            let sent = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
                client.request(
                    "textDocument/documentLink",
                    json!({ "textDocument": { "uri": uri_from_path(&path) } }),
                    tag,
                );
                true
            } else {
                self.send_ext_language_request(
                    "documentLink",
                    &path,
                    lang.lsp_id().unwrap_or("plaintext"),
                    0,
                    0,
                    None,
                    json!({}),
                    tag,
                )
            };
            if sent {
                self.link_requested = Some((key.clone(), version));
            }
        }

        // Code lenses: document-scoped, version keyed.
        if !self
            .code_lens_requested
            .as_ref()
            .is_some_and(|(p, v)| *p == key && *v == version)
        {
            self.docs[idx].code_lenses.clear();
            let tag = LspRequestTag::CodeLens {
                path: path.clone(),
                version,
            };
            let sent = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
                client.request(
                    "textDocument/codeLens",
                    json!({ "textDocument": { "uri": uri_from_path(&path) } }),
                    tag,
                );
                true
            } else {
                self.send_ext_language_request(
                    "codeLens",
                    &path,
                    lang.lsp_id().unwrap_or("plaintext"),
                    0,
                    0,
                    None,
                    json!({}),
                    tag,
                )
            };
            if sent {
                self.code_lens_requested = Some((key.clone(), version));
            }
        }

        // Flush a queued on-type formatting trigger after document sync.
        if let Some((pending_path, pending_version, ch)) = self.on_type_pending.take() {
            if Self::diag_key(&pending_path) == key && pending_version == version {
                self.send_on_type_formatting_request(idx, &path, lang, version, ch);
            }
        }

        self.poll_folding_ranges();
        self.poll_document_colors(idx, &path, &key, version, lang);
    }

    fn poll_folding_ranges(&mut self) {
        let Some(idx) = self.active else { return };
        let Some(path) = self.docs[idx].doc.path.clone() else {
            return;
        };
        let version = self.docs[idx].doc.version;
        let lang = self.docs[idx].doc.language;
        let key = Self::diag_key(&path);
        if self
            .fold_ranges_requested
            .as_ref()
            .is_some_and(|(p, v)| *p == key && *v == version)
        {
            return;
        }
        // Drop provider ranges from an older document version before asking
        // again so stale ranges never linger while the new request is in
        // flight.
        let stale = self.docs[idx]
            .provider_fold_ranges_version
            .is_some_and(|v| v != version)
            || (self.docs[idx].provider_fold_ranges_version.is_none()
                && !self.docs[idx].provider_fold_ranges.is_empty());
        if stale {
            let open = &mut self.docs[idx];
            open.provider_fold_ranges.clear();
            open.provider_fold_ranges_version = None;
            open.fold_ranges_version = None;
            open.wrap_key = None;
        }
        let tag = LspRequestTag::FoldingRange {
            path: path.clone(),
            version,
        };
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/foldingRange",
                json!({ "textDocument": { "uri": uri_from_path(&path) } }),
                tag,
            );
            self.fold_ranges_requested = Some((key, version));
            return;
        }
        if self.send_ext_language_request(
            "foldingRange",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            0,
            0,
            None,
            json!({}),
            tag,
        ) {
            self.fold_ranges_requested = Some((key, version));
        }
    }

    fn poll_document_colors(
        &mut self,
        idx: usize,
        path: &Path,
        key: &Path,
        version: u64,
        lang: Language,
    ) {
        if self
            .color_requested
            .as_ref()
            .is_some_and(|(p, v)| p == key && *v == version)
        {
            return;
        }
        self.docs[idx].color_infos.clear();
        let tag = LspRequestTag::DocumentColor {
            path: path.to_path_buf(),
            version,
        };
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/documentColor",
                json!({
                    "textDocument": { "uri": uri_from_path(path) },
                }),
                tag,
            );
            self.color_requested = Some((key.to_path_buf(), version));
            return;
        }
        if self.send_ext_language_request(
            "documentColor",
            path,
            lang.lsp_id().unwrap_or("plaintext"),
            0,
            0,
            None,
            json!({}),
            tag,
        ) {
            self.color_requested = Some((key.to_path_buf(), version));
        }
    }

    /// Request a color presentation for the color decorator at `color_idx` in
    /// the document `idx`; the first returned presentation's edits are applied.
    pub(super) fn lsp_request_color_presentation(&mut self, idx: usize, color_idx: usize) {
        let Some(open) = self.docs.get(idx) else {
            return;
        };
        let Some(info) = open.color_infos.get(color_idx).cloned() else {
            return;
        };
        let Some(path) = open.doc.path.clone() else {
            return;
        };
        let version = open.doc.version;
        let lang = open.doc.language;
        let range = info.range;
        let color = info.color;
        let tag = LspRequestTag::ColorPresentation {
            path: path.clone(),
            range,
            version,
        };
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/colorPresentation",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "color": {
                        "red": color.red,
                        "green": color.green,
                        "blue": color.blue,
                        "alpha": color.alpha,
                    },
                    "range": range,
                }),
                tag,
            );
            return;
        }
        let context = json!({
            "color": {
                "red": color.red,
                "green": color.green,
                "blue": color.blue,
                "alpha": color.alpha,
            },
            "range": range,
        });
        if !self.send_ext_language_request(
            "colorPresentation",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            range.start.line,
            range.start.character,
            Some((range.end.line, range.end.character)),
            context,
            tag,
        ) {
            self.status_message = Some("No color provider available".into());
        }
    }

    /// Queue an on-type formatting request for a typed character. The request
    /// is sent from `poll_language_features` after document changes have been
    /// synced to language servers and extension hosts.
    pub(super) fn lsp_trigger_on_type_formatting(&mut self, ch: char) {
        let Some(open) = self.active_doc() else { return };
        if !open.extra_cursors.is_empty() {
            return;
        }
        let Some(path) = open.doc.path.clone() else {
            return;
        };
        self.on_type_pending = Some((path, open.doc.version, ch));
    }

    fn send_on_type_formatting_request(
        &mut self,
        idx: usize,
        path: &Path,
        lang: Language,
        version: u64,
        ch: char,
    ) {
        let pos = self.docs[idx].doc.cursor();
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        let options = json!({ "tabSize": 4, "insertSpaces": true });
        let ch_text = ch.to_string();
        let tag = LspRequestTag::OnTypeFormatting {
            path: path.to_path_buf(),
            pos: LspPosition {
                line: pos.line as u32,
                character,
            },
            version,
        };
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/onTypeFormatting",
                json!({
                    "textDocument": { "uri": uri_from_path(path) },
                    "position": { "line": pos.line as u32, "character": character },
                    "ch": ch_text,
                    "options": options,
                }),
                tag,
            );
            return;
        }
        self.send_ext_language_request(
            "onTypeFormatting",
            path,
            lang.lsp_id().unwrap_or("plaintext"),
            pos.line as u32,
            character,
            None,
            json!({
                "ch": ch_text,
                "triggerCharacter": ch_text.clone(),
                "triggerKind": 2,
                "options": options,
            }),
            tag,
        );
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
        let Some((_, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let Some(idx) = self.active else { return };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        let client = self.lsp_clients.get(&lang).cloned();
        if let Some(client) = client {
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
        if !self.send_ext_language_request(
            "definition",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            pos.line as u32,
            character,
            None,
            json!({}),
            LspRequestTag::Definition {
                path: path.clone(),
                pos,
            },
        ) {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_trigger_completion(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((_, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let Some(idx) = self.active else { return };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        self.completion = None;
        let client = self.lsp_clients.get(&lang).cloned();
        let ext_sent = self.send_ext_language_request(
            "completion",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            pos.line as u32,
            character,
            None,
            json!({ "triggerKind": 0 }),
            LspRequestTag::Completion { path: path.clone(), pos },
        );
        let Some(client) = client else {
            if !ext_sent {
                self.status_message = Some(format!("No language server for {}", lang.name()));
            }
            return;
        };
        client.request(
            "textDocument/completion",
            json!({
                "textDocument": { "uri": uri_from_path(&path) },
                "position": { "line": pos.line, "character": character },
            }),
            LspRequestTag::Completion { path, pos },
        );
    }

    pub(super) fn lsp_request_hover(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((_, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let Some(idx) = self.active else { return };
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
        if !self.send_ext_language_request(
            "hover",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            pos.line as u32,
            character,
            None,
            json!({}),
            LspRequestTag::Hover {
                path: path.clone(),
                pos,
            },
        ) {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    /// Request parameter hints from the language server or an extension
    /// signature help provider (`trigger_kind`: 1 invoke, 2 trigger character).
    pub(super) fn lsp_trigger_signature_help(
        &mut self,
        trigger_kind: u32,
        trigger_character: Option<char>,
        cx: &mut Context<Self>,
    ) {
        self.ensure_lsp_services(cx);
        let Some((_, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let Some(idx) = self.active else { return };
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        let lsp_pos = LspPosition {
            line: pos.line as u32,
            character,
        };
        let trigger_text = trigger_character.map(|c| c.to_string());
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            let mut context = json!({ "triggerKind": trigger_kind, "isRetrigger": false });
            if let Some(ch) = &trigger_text {
                context["triggerCharacter"] = json!(ch);
            }
            client.request(
                "textDocument/signatureHelp",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                    "context": context,
                }),
                LspRequestTag::SignatureHelp {
                    path: path.clone(),
                    pos: lsp_pos,
                },
            );
            return;
        }
        let mut context = json!({ "triggerKind": trigger_kind });
        if let Some(ch) = &trigger_text {
            context["triggerCharacter"] = json!(ch);
        }
        if !self.send_ext_language_request(
            "signatureHelp",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            pos.line as u32,
            character,
            None,
            context,
            LspRequestTag::SignatureHelp {
                path: path.clone(),
                pos: lsp_pos,
            },
        ) {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_request_formatting_for(&mut self, idx: usize, path: PathBuf, save_after: bool) {
        let Some(open) = self.docs.get(idx) else {
            return;
        };
        let Some(client) = self.lsp_clients.get(&open.doc.language).cloned() else {
            let lang = open.doc.language;
            if self.send_ext_language_request(
                "formatting",
                &path,
                lang.lsp_id().unwrap_or("plaintext"),
                0,
                0,
                None,
                json!({ "options": { "tabSize": 4, "insertSpaces": true } }),
                LspRequestTag::Formatting {
                    path: path.clone(),
                    save_after,
                },
            ) {
                return;
            }
            if save_after {
                self.formatting_before_save = true;
                self.save_doc(idx);
                self.formatting_before_save = false;
            }
            return;
        };
        client.request(
            "textDocument/formatting",
            json!({
                "textDocument": { "uri": uri_from_path(&path) },
                "options": { "tabSize": 4, "insertSpaces": true },
            }),
            LspRequestTag::Formatting { path, save_after },
        );
    }

    pub(super) fn lsp_request_symbols(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some((_, path, lang, _)) = self.active_doc_lsp_target() else {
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
        if !self.send_ext_language_request(
            "documentSymbol",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            0,
            0,
            None,
            json!({}),
            LspRequestTag::DocumentSymbol {
                path: path.clone(),
            },
        ) {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_request_workspace_symbols(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let lang = self
            .active_doc()
            .map(|o| o.doc.language)
            .unwrap_or(Language::Plain);
        let query = String::new();
        let tag = LspRequestTag::WorkspaceSymbol {
            query: query.clone(),
        };
        let mut sent = false;
        let clients: Vec<LspClient> = self.lsp_clients.values().cloned().collect();
        for client in clients {
            client.request(
                "workspace/symbol",
                json!({ "query": query }),
                tag.clone(),
            );
            sent = true;
        }
        if self.send_ext_language_request(
            "workspaceSymbol",
            Path::new(""),
            lang.lsp_id().unwrap_or("plaintext"),
            0,
            0,
            None,
            json!({ "query": query }),
            tag,
        ) {
            sent = true;
        }
        if !sent {
            self.status_message =
                Some("No language server available for workspace symbols".into());
        }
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
        let _ = idx;
        if !self.send_ext_language_request(
            "formatting",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            0,
            0,
            None,
            json!({ "options": { "tabSize": 4, "insertSpaces": true } }),
            LspRequestTag::Formatting {
                path: path.clone(),
                save_after: false,
            },
        ) {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    fn active_path_matches(&self, path: &Path) -> bool {
        self.active_doc()
            .and_then(|o| o.doc.path.as_ref())
            .is_some_and(|p| Self::diag_key(p) == Self::diag_key(path))
    }

    /// If `pos` lies inside a stored document link for the active document,
    /// open its target: local files load in the editor, external targets
    /// surface their URI in the status bar. Returns true when a link handled
    /// the click.
    pub(super) fn open_document_link_at(&mut self, pos: Position) -> bool {
        let Some(idx) = self.active else { return false };
        if self.docs[idx].doc_links.is_empty() {
            return false;
        }
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let ucol = utf16_col(&line_text, pos.col);
        let uline = pos.line as u32;
        let link = self.docs[idx]
            .doc_links
            .iter()
            .find(|link| {
                let r = &link.range;
                let after_start = uline > r.start.line
                    || (uline == r.start.line && ucol >= r.start.character);
                let before_end = uline < r.end.line
                    || (uline == r.end.line && ucol <= r.end.character);
                after_start && before_end
            })
            .cloned();
        let Some(link) = link else {
            return false;
        };
        if let Some(path) = link.path {
            if path.exists() {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                self.load_file(&path);
                self.status_message = Some(format!("Opened link: {name}"));
                return true;
            }
        }
        if let Some(target) = link.target {
            self.status_message = Some(format!("Link: {target}"));
            return true;
        }
        false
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
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": lsp_pos.line, "character": lsp_pos.character },
                    "context": { "includeDeclaration": true },
                }),
                LspRequestTag::References {
                    path,
                    pos: lsp_pos,
                },
            );
            return;
        }
        if !self.send_ext_language_request(
            "references",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            lsp_pos.line,
            lsp_pos.character,
            None,
            json!({ "includeDeclaration": true }),
            LspRequestTag::References {
                path: path.clone(),
                pos: lsp_pos,
            },
        ) {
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

    pub(super) fn on_lsp_response(
        &mut self,
        tag: LspRequestTag,
        result: Result<serde_json::Value, String>,
    ) {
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
            LspRequestTag::InlayHints { path, version } => {
                let Ok(value) = result else {
                    return;
                };
                let key = Self::diag_key(&path);
                let Some(idx) = self
                    .docs
                    .iter()
                    .position(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
                else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                self.docs[idx].inlay_hints = parse_inlay_hints(&value);
            }
            LspRequestTag::DocumentColor { path, version } => {
                let Ok(value) = result else {
                    return;
                };
                let key = Self::diag_key(&path);
                let Some(idx) = self
                    .docs
                    .iter()
                    .position(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
                else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                self.docs[idx].color_infos = parse_color_informations(&value);
            }
            LspRequestTag::ColorPresentation {
                path, version, ..
            } => {
                let Ok(value) = result else {
                    self.status_message = Some("Color presentation failed".into());
                    return;
                };
                let key = Self::diag_key(&path);
                let Some(idx) = self
                    .docs
                    .iter()
                    .position(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
                else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                let presentations = parse_color_presentations(&value);
                let Some(first) = presentations.first() else {
                    self.status_message = Some("No color presentations".into());
                    return;
                };
                let mut edits: Vec<TextEdit> = Vec::new();
                if let Some(edit) = &first.text_edit {
                    edits.push(edit.clone());
                }
                edits.extend(first.additional_text_edits.iter().cloned());
                if edits.is_empty() {
                    self.status_message = Some(format!("Color presentation: {}", first.label));
                    return;
                }
                apply_edits_to_doc(&mut self.docs[idx].doc, &edits);
                self.ensure_cursor_visible();
                self.status_message = Some(format!("Color applied: {}", first.label));
            }
            LspRequestTag::CodeLens { path, version } => {
                let Ok(value) = result else {
                    return;
                };
                let key = Self::diag_key(&path);
                let Some(idx) = self
                    .docs
                    .iter()
                    .position(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
                else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                self.docs[idx].code_lenses = parse_code_lenses(&value);
            }
            LspRequestTag::OnTypeFormatting {
                path,
                pos: _,
                version,
            } => {
                let Ok(value) = result else {
                    return;
                };
                let Some(idx) = self.active else { return };
                let key = Self::diag_key(&path);
                if self.docs[idx]
                    .doc
                    .path
                    .as_deref()
                    .map(Self::diag_key)
                    .as_deref()
                    != Some(key.as_path())
                {
                    return;
                }
                if self.docs[idx].doc.version != version {
                    return;
                }
                let edits = parse_text_edits(&value);
                if edits.is_empty() {
                    return;
                }
                apply_edits_to_doc(&mut self.docs[idx].doc, &edits);
                self.docs[idx].max_line_cols =
                    super::compute_max_line_cols(&self.docs[idx].doc);
                let clamped = self.docs[idx].doc.clamp_pos(self.docs[idx].doc.cursor());
                self.docs[idx].doc.set_cursor(clamped, false);
                self.ensure_cursor_visible();
            }
            LspRequestTag::DocumentHighlight { path, version, pos } => {
                let Ok(value) = result else {
                    return;
                };
                let key = Self::diag_key(&path);
                let Some(idx) = self
                    .docs
                    .iter()
                    .position(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
                else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                if self.active == Some(idx) && self.docs[idx].doc.cursor() != pos {
                    return;
                }
                self.docs[idx].doc_highlights = parse_document_highlights(&value);
            }
            LspRequestTag::DocumentLink { path, version } => {
                let Ok(value) = result else {
                    return;
                };
                let key = Self::diag_key(&path);
                let Some(idx) = self
                    .docs
                    .iter()
                    .position(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
                else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                self.docs[idx].doc_links = parse_document_links(&value);
            }
            LspRequestTag::SignatureHelp { path, pos } => {
                let Ok(value) = result else {
                    return;
                };
                if !self.active_path_matches(&path) {
                    return;
                }
                let Some(help) = parse_signature_help(&value) else {
                    if self.signature_help.as_ref().is_some_and(|state| {
                        Self::diag_key(&state.path) == Self::diag_key(&path)
                            && state.pos == pos
                    }) {
                        self.signature_help = None;
                    }
                    return;
                };
                let selected_signature = (help.active_signature as usize)
                    .min(help.signatures.len().saturating_sub(1));
                let active_parameter = help
                    .signatures
                    .get(selected_signature)
                    .and_then(|sig| sig.active_parameter)
                    .map(|p| p as usize)
                    .unwrap_or(help.active_parameter as usize);
                self.signature_help = Some(super::SignatureHelpState {
                    help,
                    pos,
                    path,
                    selected_signature,
                    active_parameter,
                });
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
            LspRequestTag::WorkspaceSymbol { query: _ } => {
                let Ok(value) = result else {
                    self.status_message = Some("Workspace symbols request failed".into());
                    return;
                };
                let syms = parse_symbols(&value, None);
                if syms.is_empty() {
                    self.status_message = Some("No workspace symbols found".into());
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
            LspRequestTag::FoldingRange { path, version } => {
                let Ok(value) = result else {
                    return;
                };
                let key = Self::diag_key(&path);
                let Some(idx) = self
                    .docs
                    .iter()
                    .position(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
                else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                let line_count = self.docs[idx].doc.line_count();
                let max_line = line_count.saturating_sub(1);
                let ranges = parse_folding_ranges(&value)
                    .into_iter()
                    .filter_map(|fr| {
                        let start = fr.start_line.min(max_line);
                        let end = fr.end_line.min(max_line);
                        (end > start).then_some((start, end))
                    })
                    .collect();
                let ranges = merge_fold_ranges(ranges);
                {
                    let open = &mut self.docs[idx];
                    open.provider_fold_ranges = ranges;
                    open.provider_fold_ranges_version = Some(version);
                    open.fold_ranges_version = None;
                    open.wrap_key = None;
                }
                if self.active == Some(idx) {
                    self.refresh_active_wrap();
                }
            }
            LspRequestTag::SelectionRange {
                path,
                pos,
                version,
            } => {
                let key = Self::diag_key(&path);
                let Ok(value) = result else {
                    if self.selection_pending.as_ref().is_some_and(|pending| {
                        pending.path_key == key
                            && pending.version == version
                            && pending.pos == pos
                    }) {
                        self.selection_pending = None;
                        self.status_message = Some("Selection range request failed".into());
                    }
                    return;
                };
                let Some(pending) = self.selection_pending.as_ref() else {
                    return;
                };
                if pending.path_key != key || pending.version != version || pending.pos != pos {
                    return;
                }
                let pending = self.selection_pending.take().unwrap();
                if !self.active_path_matches(&path) {
                    return;
                }
                let Some(idx) = self
                    .docs
                    .iter()
                    .position(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
                else {
                    return;
                };
                if self.docs[idx].doc.version != version {
                    return;
                }
                let mut chains = parse_selection_ranges(&value);
                let Some(mut chain) = chains.drain(..).next() else {
                    self.status_message = Some("No selection range available".into());
                    return;
                };
                sort_selection_chain(&mut chain);
                if chain.is_empty() {
                    self.status_message = Some("No selection range available".into());
                    return;
                }
                let base = pending.base;
                match pending.direction {
                    SelectionDirection::Expand => {
                        let candidate = chain.iter().position(|range| {
                            let r = selection_range_positions(&self.docs[idx].doc, *range);
                            range_strictly_contains(r, base)
                        });
                        if let Some(index) = candidate {
                            self.apply_selection_range(idx, chain[index]);
                            self.selection_chain = Some(SelectionChainState {
                                path_key: key,
                                version,
                                chain,
                                index,
                                cursor: pending.cursor,
                            });
                            self.status_message = Some("Expanded selection".into());
                        } else {
                            self.status_message = Some("No larger selection".into());
                        }
                    }
                    SelectionDirection::Shrink => {
                        let mut candidate = None;
                        for (index, range) in chain.iter().enumerate() {
                            let r = selection_range_positions(&self.docs[idx].doc, *range);
                            if r != base && range_strictly_contains(base, r) {
                                candidate = Some(index);
                            }
                        }
                        if let Some(index) = candidate {
                            self.apply_selection_range(idx, chain[index]);
                            self.selection_chain = Some(SelectionChainState {
                                path_key: key,
                                version,
                                chain,
                                index,
                                cursor: pending.cursor,
                            });
                            self.status_message = Some("Shrank selection".into());
                        } else if base.0 != base.1 {
                            let cursor = self.docs[idx].doc.clamp_pos(pending.cursor);
                            self.docs[idx].doc.set_cursor(cursor, false);
                            self.selection_chain = None;
                            self.ensure_cursor_visible();
                            self.status_message = Some("Shrank selection".into());
                        } else {
                            self.status_message = Some("No smaller selection".into());
                        }
                    }
                }
            }
            LspRequestTag::ExecuteCommand { command } => match result {
                Ok(_) => self.status_message = Some(format!("Command completed: {command}")),
                Err(e) => self.status_message = Some(format!("Command failed: {e}")),
            },
        }
    }

    fn apply_selection_range(&mut self, idx: usize, range: LspRange) {
        {
            let open = &mut self.docs[idx];
            let (start, end) = selection_range_positions(&open.doc, range);
            open.doc.set_selection(start, end);
        }
        self.ensure_cursor_visible();
    }

    pub(super) fn expand_selection_range(&mut self, cx: &mut Context<Self>) {
        self.step_selection_range(SelectionDirection::Expand, cx);
    }

    pub(super) fn shrink_selection_range(&mut self, cx: &mut Context<Self>) {
        self.step_selection_range(SelectionDirection::Shrink, cx);
    }

    fn step_selection_range(&mut self, direction: SelectionDirection, cx: &mut Context<Self>) {
        self.ensure_lsp_services(cx);
        let Some(idx) = self.active else { return };
        let Some(path) = self.docs[idx].doc.path.clone() else {
            self.status_message = Some("No language server for untitled document".into());
            cx.notify();
            return;
        };
        let version = self.docs[idx].doc.version;
        let key = Self::diag_key(&path);
        let selection = self.docs[idx].doc.selection;
        let base = selection.normalized();
        if let Some(state) = self.selection_chain.clone() {
            let valid = state.path_key == key && state.version == version;
            if valid {
                if let Some(active_range) = state.chain.get(state.index).copied() {
                    let active = selection_range_positions(&self.docs[idx].doc, active_range);
                    if active == base {
                        match direction {
                            SelectionDirection::Expand => {
                                let next = state
                                    .chain
                                    .iter()
                                    .enumerate()
                                    .skip(state.index + 1)
                                    .find(|(_, range)| {
                                        let r = selection_range_positions(
                                            &self.docs[idx].doc,
                                            **range,
                                        );
                                        range_strictly_contains(r, active)
                                    })
                                    .map(|(i, _)| i);
                                if let Some(index) = next {
                                    let range = state.chain[index];
                                    self.apply_selection_range(idx, range);
                                    if let Some(chain_state) = self.selection_chain.as_mut() {
                                        chain_state.index = index;
                                    }
                                    self.status_message = Some("Expanded selection".into());
                                } else {
                                    self.status_message = Some("No larger selection".into());
                                }
                                cx.notify();
                                return;
                            }
                            SelectionDirection::Shrink => {
                                let prev = (0..state.index).rev().find(|&i| {
                                    let r = selection_range_positions(
                                        &self.docs[idx].doc,
                                        state.chain[i],
                                    );
                                    range_strictly_contains(active, r)
                                });
                                if let Some(index) = prev {
                                    let range = state.chain[index];
                                    self.apply_selection_range(idx, range);
                                    if let Some(chain_state) = self.selection_chain.as_mut() {
                                        chain_state.index = index;
                                    }
                                    self.status_message = Some("Shrank selection".into());
                                } else {
                                    let cursor = self.docs[idx].doc.clamp_pos(state.cursor);
                                    self.docs[idx].doc.set_cursor(cursor, false);
                                    self.selection_chain = None;
                                    self.ensure_cursor_visible();
                                    self.status_message = Some("Shrank selection".into());
                                }
                                cx.notify();
                                return;
                            }
                        }
                    }
                }
            }
        }
        // No usable chain: ask the provider at the current cursor.
        let cursor = self.docs[idx].doc.cursor();
        let line_text = self.docs[idx].doc.line(cursor.line).into_owned();
        let character = utf16_col(&line_text, cursor.col);
        let lsp_pos = LspPosition {
            line: cursor.line as u32,
            character,
        };
        let tag = LspRequestTag::SelectionRange {
            path: path.clone(),
            pos: lsp_pos,
            version,
        };
        self.selection_chain = None;
        self.selection_pending = Some(SelectionPendingState {
            path_key: key,
            version,
            pos: lsp_pos,
            direction,
            base,
            cursor,
        });
        let lang = self.docs[idx].doc.language;
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/selectionRange",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "positions": [{ "line": lsp_pos.line, "character": lsp_pos.character }],
                }),
                tag,
            );
            return;
        }
        let context = json!({
            "positions": [{ "line": lsp_pos.line, "character": lsp_pos.character }],
        });
        if !self.send_ext_language_request(
            "selectionRange",
            &path,
            lang.lsp_id().unwrap_or("plaintext"),
            lsp_pos.line,
            lsp_pos.character,
            None,
            context,
            tag,
        ) {
            self.selection_pending = None;
            self.status_message = Some(format!("No language server for {}", lang.name()));
            cx.notify();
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
        apply_edits_to_doc(&mut self.docs[idx].doc, edits);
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

    /// Keys while the signature help popup is open. Returns true when consumed.
    pub(super) fn signature_help_key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let key = e.keystroke.key.as_str();
        let shift = e.keystroke.modifiers.shift;
        match key {
            "Escape" => {
                self.signature_help = None;
                cx.notify();
                true
            }
            "Up" | "Down" => {
                let Some(state) = self.signature_help.as_mut() else {
                    return false;
                };
                let count = state.help.signatures.len();
                if count <= 1 {
                    return false;
                }
                let up = key == "Up";
                if up {
                    state.selected_signature = if state.selected_signature == 0 {
                        count - 1
                    } else {
                        state.selected_signature - 1
                    };
                } else {
                    state.selected_signature = (state.selected_signature + 1) % count;
                }
                let sig = &state.help.signatures[state.selected_signature];
                state.active_parameter = sig
                    .active_parameter
                    .map(|p| p as usize)
                    .unwrap_or(state.help.active_parameter as usize);
                cx.notify();
                true
            }
            "Tab" | "ISO_Left_Tab" | "BackTab" => {
                let Some(state) = self.signature_help.as_mut() else {
                    return false;
                };
                let Some(sig) = state.help.signatures.get(
                    state
                        .selected_signature
                        .min(state.help.signatures.len().saturating_sub(1)),
                ) else {
                    return false;
                };
                let count = sig.parameters.len();
                if count == 0 {
                    return false;
                }
                if shift || key != "Tab" {
                    state.active_parameter = if state.active_parameter == 0 {
                        count - 1
                    } else {
                        state.active_parameter - 1
                    };
                } else {
                    state.active_parameter = (state.active_parameter + 1) % count;
                }
                cx.notify();
                true
            }
            _ => false,
        }
    }

    pub(super) fn render_signature_popup(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let state = self.signature_help.clone()?;
        let idx = self.active?;
        let open = &self.docs[idx];
        let active_key = open.doc.path.as_ref().map(|p| Self::diag_key(p));
        if active_key.as_ref() != Some(&Self::diag_key(&state.path)) {
            return None;
        }
        let vp_w = self.geom.vp_w;
        let vp_h = self.geom.vp_h;
        let line_idx = (state.pos.line as usize)
            .min(open.doc.line_count().saturating_sub(1));
        let line = open.doc.line(line_idx).into_owned();
        let col = char_col_from_utf16(&line, state.pos.character);
        let disp = display_col(&line, col);
        let x = (self.gutter_w + TEXT_PAD + disp as f32 * self.char_w - open.scroll_x)
            .clamp(4.0, (vp_w - 480.0).max(4.0));
        let selected = state
            .selected_signature
            .min(state.help.signatures.len().saturating_sub(1));
        let sig = &state.help.signatures[selected];
        let label_chars: Vec<char> = sig.label.chars().collect();
        let active_param = sig.parameters.get(state.active_parameter);
        let highlight = active_param.and_then(|param| {
            if let Some(range) = param.label_range {
                return Some(range);
            }
            if param.label.is_empty() {
                return None;
            }
            let needle: Vec<char> = param.label.chars().collect();
            label_chars
                .windows(needle.len())
                .position(|window| window == needle.as_slice())
                .map(|start| (start, start + needle.len()))
        });
        let mut label_row = div().id("signature-label").class("signature-label");
        match highlight {
            Some((start, end)) if start < end && end <= label_chars.len() => {
                let before: String = label_chars[..start].iter().collect();
                let active: String = label_chars[start..end].iter().collect();
                let after: String = label_chars[end..].iter().collect();
                if !before.is_empty() {
                    label_row = label_row.child(span().child(before));
                }
                label_row = label_row
                    .child(span().id("signature-active-param").class("sig-param active").child(active));
                if !after.is_empty() {
                    label_row = label_row.child(span().child(after));
                }
            }
            _ => {
                label_row = label_row.child(span().child(sig.label.clone()));
            }
        }
        let mut doc_lines: Vec<String> = Vec::new();
        for line in sig.documentation.lines() {
            if !line.trim().is_empty() {
                doc_lines.push(line.to_string());
            }
            if doc_lines.len() >= 2 {
                break;
            }
        }
        let param_doc = active_param
            .map(|param| param.documentation.clone())
            .unwrap_or_default();
        let est_h = 16.0
            + doc_lines.len() as f32 * 16.0
            + if param_doc.trim().is_empty() { 0.0 } else { 18.0 }
            + if state.help.signatures.len() > 1 { 16.0 } else { 0.0 };
        let mut y = state.pos.line as f32 * LINE_H - open.scroll_y + LINE_H + 2.0;
        if y + est_h > vp_h - 4.0 {
            y = (state.pos.line as f32 * LINE_H - open.scroll_y - est_h - 4.0).max(4.0);
        }
        let mut popup = div()
            .id("signature-popup")
            .class("signature-popup")
            .left(px(x))
            .top(px(y))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(label_row);
        for doc_line in doc_lines {
            popup = popup.child(div().class("signature-doc").child(doc_line));
        }
        if !param_doc.trim().is_empty() {
            let first = param_doc.lines().next().unwrap_or("").to_string();
            popup = popup.child(div().class("signature-param-doc").child(first));
        }
        if state.help.signatures.len() > 1 {
            popup = popup.child(
                div()
                    .id("signature-count")
                    .class("signature-count")
                    .child(format!("{} of {}", selected + 1, state.help.signatures.len())),
            );
        }
        let _ = cx;
        Some(popup)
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

    // ---- diagnostics helpers ------------------------------------------------

    pub fn diagnostics_for(&self, path: &Path) -> Vec<Diagnostic> {
        if let Some(hit) = self.diagnostics.get(path) {
            return hit.clone();
        }
        let key = Self::diag_key(path);
        self.diagnostics.get(&key).cloned().unwrap_or_default()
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

#[derive(Default)]
struct WorkspaceEditStats {
    files: usize,
    edits: usize,
    errors: Vec<String>,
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
