//! Language Server Protocol client.
//!
//! One `LspClient` per (workspace, language): spawns the server process, speaks
//! `Content-Length` framed JSON-RPC over pipes in dedicated threads, gates
//! application messages until `initialize`/`initialized` completes, replies to
//! server-initiated requests (`workspace/configuration`, registrations), and
//! forwards responses/notifications to a callback.
//!
//! The workbench callback posts events to the UI thread through BUI's
//! `UiSender`; this module itself has no UI dependency beyond `serde`.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

use lsp_server::{Message, Notification, Request, RequestId, Response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::model::document::{Position, char_col_from_utf16};

pub type LspCallback = Arc<dyn Fn(LspEvent) + Send + Sync>;

#[derive(Clone, Debug)]
pub struct ServerSpec {
    /// LSP languageId (rust, c, cpp, go, typescript, python, ...).
    pub language_id: String,
    pub command: Vec<String>,
    pub root: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextDocumentSyncKind {
    #[default]
    Incremental,
    Full,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderCapability {
    pub enabled: bool,
    pub trigger_characters: Vec<String>,
    pub resolve: bool,
    pub all_commit_characters: Vec<String>,
}

impl Default for ProviderCapability {
    fn default() -> Self {
        Self {
            enabled: true,
            trigger_characters: Vec::new(),
            resolve: false,
            all_commit_characters: Vec::new(),
        }
    }
}

/// Decoded `semanticTokensProvider` server capabilities and legend.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SemanticTokensCapability {
    pub enabled: bool,
    pub token_types: Vec<String>,
    pub token_modifiers: Vec<String>,
    pub full: bool,
    pub delta: bool,
}

impl SemanticTokensCapability {
    pub fn type_name(&self, index: u32) -> Option<&str> {
        self.token_types.get(index as usize).map(String::as_str)
    }
}

fn semantic_tokens_capability(raw: Option<&Value>) -> SemanticTokensCapability {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return SemanticTokensCapability::default();
    };
    let legend = obj.get("legend").and_then(Value::as_object);
    let names = |key: &str| {
        legend
            .and_then(|legend| legend.get(key))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let full_value = obj.get("full");
    let full = match full_value {
        Some(Value::Bool(enabled)) => *enabled,
        None | Some(Value::Null) | Some(Value::Object(_)) => true,
        Some(_) => true,
    };
    let delta = full_value
        .and_then(Value::as_object)
        .and_then(|full| full.get("delta"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    SemanticTokensCapability {
        enabled: true,
        token_types: names("tokenTypes"),
        token_modifiers: names("tokenModifiers"),
        full,
        delta,
    }
}

/// Parsed subset of LSP `ServerCapabilities`.
///
/// Capability gating is deliberately permissive: a missing or `null` key
/// leaves the corresponding feature enabled, and only an explicit `false`
/// (or an explicit `null`/`false` inside `textDocumentSync`) disables it.
/// Server-advertised workspace file operation notifications.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileOperationCapabilities {
    pub did_create: bool,
    pub did_rename: bool,
    pub did_delete: bool,
    pub will_create: bool,
    pub will_rename: bool,
    pub will_delete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerCapabilities {
    pub sync_kind: TextDocumentSyncKind,
    pub open_close: bool,
    pub save: bool,
    pub save_include_text: bool,
    pub completion: ProviderCapability,
    pub signature_help: ProviderCapability,
    pub on_type_formatting: ProviderCapability,
    pub hover: bool,
    pub definition: bool,
    pub references: bool,
    pub document_symbol: bool,
    pub workspace_symbol: bool,
    pub formatting: bool,
    pub range_formatting: bool,
    pub rename: bool,
    pub code_action: bool,
    pub code_action_resolve: bool,
    pub execute_command: bool,
    pub document_highlight: bool,
    pub document_link: bool,
    pub document_color: bool,
    pub selection_range: bool,
    pub linked_editing: bool,
    pub call_hierarchy: bool,
    pub type_hierarchy: bool,
    pub folding_range: bool,
    pub semantic_tokens: SemanticTokensCapability,
    pub inlay_hint: bool,
    pub inlay_hint_resolve: bool,
    pub code_lens: bool,
    pub code_lens_resolve: bool,
    pub file_operations: FileOperationCapabilities,
}

impl Default for ServerCapabilities {
    fn default() -> Self {
        Self {
            sync_kind: TextDocumentSyncKind::Incremental,
            open_close: true,
            save: true,
            save_include_text: false,
            completion: ProviderCapability::default(),
            signature_help: ProviderCapability::default(),
            on_type_formatting: ProviderCapability::default(),
            hover: true,
            definition: true,
            references: true,
            document_symbol: true,
            workspace_symbol: true,
            formatting: true,
            range_formatting: true,
            rename: true,
            code_action: true,
            code_action_resolve: false,
            execute_command: true,
            document_highlight: true,
            document_link: true,
            document_color: true,
            selection_range: true,
            linked_editing: true,
            call_hierarchy: true,
            type_hierarchy: true,
            folding_range: true,
            semantic_tokens: SemanticTokensCapability::default(),
            inlay_hint: true,
            inlay_hint_resolve: false,
            code_lens: true,
            code_lens_resolve: false,
            file_operations: FileOperationCapabilities::default(),
        }
    }
}

fn capability_key_enabled(caps: &serde_json::Map<String, Value>, key: &str) -> bool {
    match caps.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::Bool(enabled)) => *enabled,
        Some(_) => true,
    }
}

fn provider_object_flag(raw: Option<&Value>, key: &str) -> bool {
    raw.and_then(Value::as_object)
        .and_then(|obj| obj.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Parse `capabilities.workspace.fileOperations`. Each operation is present
/// with a filter array (or `true`) when the server wants notifications; a
/// missing, `null`, `false`, or empty-filter entry disables it.
fn parse_file_operations(map: Option<&serde_json::Map<String, Value>>) -> FileOperationCapabilities {
    let Some(ops) = map
        .and_then(|m| m.get("workspace"))
        .and_then(Value::as_object)
        .and_then(|w| w.get("fileOperations"))
        .and_then(Value::as_object)
    else {
        return FileOperationCapabilities::default();
    };
    let enabled = |key: &str| match ops.get(key) {
        Some(Value::Bool(true)) => true,
        Some(Value::Array(filters)) => !filters.is_empty(),
        Some(Value::Object(_)) => true,
        _ => false,
    };
    FileOperationCapabilities {
        did_create: enabled("didCreate"),
        did_rename: enabled("didRename"),
        did_delete: enabled("didDelete"),
        will_create: enabled("willCreate"),
        will_rename: enabled("willRename"),
        will_delete: enabled("willDelete"),
    }
}

fn disabled_provider() -> ProviderCapability {
    ProviderCapability {
        enabled: false,
        ..ProviderCapability::default()
    }
}

fn push_trigger_char(list: &mut Vec<String>, text: &str) {
    if !text.is_empty() && !list.iter().any(|c| c == text) {
        list.push(text.to_string());
    }
}

fn collect_raw_trigger_characters(
    obj: &serde_json::Map<String, Value>,
    list: &mut Vec<String>,
) {
    if let Some(items) = obj.get("triggerCharacters").and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.as_str() {
                push_trigger_char(list, text);
            }
        }
    }
}

fn collect_legacy_trigger_fields(obj: &serde_json::Map<String, Value>, list: &mut Vec<String>) {
    if let Some(first) = obj.get("firstTriggerCharacter").and_then(Value::as_str) {
        push_trigger_char(list, first);
    }
    if let Some(items) = obj.get("moreTriggerCharacter").and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.as_str() {
                push_trigger_char(list, text);
            }
        }
    }
}

fn typed_bool_capability<T: DeserializeOwned>(
    raw: Option<&Value>,
    enabled: impl FnOnce(&T) -> bool,
) -> bool {
    match raw {
        None | Some(Value::Null) => true,
        Some(Value::Bool(enabled)) => *enabled,
        Some(raw) => serde_json::from_value::<T>(raw.clone())
            .map(|typed| enabled(&typed))
            .unwrap_or(true),
    }
}

fn typed_oneof_bool_capability<T: DeserializeOwned>(raw: Option<&Value>) -> bool {
    typed_bool_capability::<lsp_types::OneOf<bool, T>>(raw, |provider| {
        !matches!(provider, lsp_types::OneOf::Left(false))
    })
}

fn completion_capability(
    typed: Option<&lsp_types::CompletionOptions>,
    caps: &serde_json::Map<String, Value>,
) -> ProviderCapability {
    if !capability_key_enabled(caps, "completionProvider") {
        return disabled_provider();
    }
    let mut out = ProviderCapability::default();
    let raw = caps.get("completionProvider");
    let raw_object = raw.and_then(Value::as_object);
    let parsed = typed.cloned().or_else(|| {
        raw.filter(|v| v.is_object())
            .and_then(|v| serde_json::from_value::<lsp_types::CompletionOptions>(v.clone()).ok())
    });
    if let Some(options) = parsed {
        for trigger in options.trigger_characters.unwrap_or_default() {
            push_trigger_char(&mut out.trigger_characters, &trigger);
        }
        for commit in options.all_commit_characters.unwrap_or_default() {
            if out.all_commit_characters.len() < 64 {
                push_trigger_char(&mut out.all_commit_characters, &commit);
            }
        }
        out.resolve = options.resolve_provider.unwrap_or(false);
    } else if let Some(obj) = raw_object {
        collect_raw_trigger_characters(obj, &mut out.trigger_characters);
    }
    if let Some(obj) = raw_object {
        collect_legacy_trigger_fields(obj, &mut out.trigger_characters);
        if let Some(resolve) = obj.get("resolveProvider").and_then(Value::as_bool) {
            out.resolve |= resolve;
        }
        if let Some(items) = obj.get("allCommitCharacters").and_then(Value::as_array) {
            for item in items {
                if out.all_commit_characters.len() >= 64 {
                    break;
                }
                if let Some(text) = item.as_str() {
                    push_trigger_char(&mut out.all_commit_characters, text);
                }
            }
        }
    }
    out
}

fn signature_help_capability(
    typed: Option<&lsp_types::SignatureHelpOptions>,
    caps: &serde_json::Map<String, Value>,
) -> ProviderCapability {
    if !capability_key_enabled(caps, "signatureHelpProvider") {
        return disabled_provider();
    }
    let mut out = ProviderCapability::default();
    let raw = caps.get("signatureHelpProvider");
    let raw_object = raw.and_then(Value::as_object);
    let parsed = typed.cloned().or_else(|| {
        raw.filter(|v| v.is_object())
            .and_then(|v| serde_json::from_value::<lsp_types::SignatureHelpOptions>(v.clone()).ok())
    });
    if let Some(options) = parsed {
        for trigger in options.trigger_characters.unwrap_or_default() {
            push_trigger_char(&mut out.trigger_characters, &trigger);
        }
    } else if let Some(obj) = raw_object {
        collect_raw_trigger_characters(obj, &mut out.trigger_characters);
    }
    if let Some(obj) = raw_object {
        collect_legacy_trigger_fields(obj, &mut out.trigger_characters);
        out.resolve = obj
            .get("resolveProvider")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    }
    out
}

fn on_type_formatting_capability(
    typed: Option<&lsp_types::DocumentOnTypeFormattingOptions>,
    caps: &serde_json::Map<String, Value>,
) -> ProviderCapability {
    if !capability_key_enabled(caps, "onTypeFormattingProvider") {
        return disabled_provider();
    }
    let mut out = ProviderCapability::default();
    let raw = caps.get("onTypeFormattingProvider");
    let raw_object = raw.and_then(Value::as_object);
    let parsed = typed.cloned().or_else(|| {
        raw.filter(|v| v.is_object()).and_then(|v| {
            serde_json::from_value::<lsp_types::DocumentOnTypeFormattingOptions>(v.clone()).ok()
        })
    });
    if let Some(obj) = raw_object {
        collect_raw_trigger_characters(obj, &mut out.trigger_characters);
        out.resolve = obj
            .get("resolveProvider")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    }
    if let Some(options) = parsed {
        push_trigger_char(&mut out.trigger_characters, &options.first_trigger_character);
        for trigger in options.more_trigger_character.unwrap_or_default() {
            push_trigger_char(&mut out.trigger_characters, &trigger);
        }
    } else if let Some(obj) = raw_object {
        collect_legacy_trigger_fields(obj, &mut out.trigger_characters);
    }
    out
}

fn sync_kind_from_lsp(kind: lsp_types::TextDocumentSyncKind) -> TextDocumentSyncKind {
    match serde_json::to_value(kind).ok().and_then(|v| v.as_i64()) {
        Some(0) => TextDocumentSyncKind::None,
        Some(1) => TextDocumentSyncKind::Full,
        _ => TextDocumentSyncKind::Incremental,
    }
}

fn apply_sync_raw(out: &mut ServerCapabilities, sync: &Value) {
    match sync {
        Value::Null => {}
        Value::Number(_) => {
            out.sync_kind =
                serde_json::from_value::<lsp_types::TextDocumentSyncKind>(sync.clone())
                    .map(sync_kind_from_lsp)
                    .unwrap_or(TextDocumentSyncKind::Incremental);
            out.open_close = true;
            out.save = true;
        }
        Value::Object(opts) => {
            if let Some(change) = opts.get("change") {
                out.sync_kind =
                    serde_json::from_value::<lsp_types::TextDocumentSyncKind>(change.clone())
                        .map(sync_kind_from_lsp)
                        .unwrap_or(TextDocumentSyncKind::Incremental);
            } else {
                out.sync_kind = TextDocumentSyncKind::Incremental;
            }
            if let Some(open_close) = opts.get("openClose") {
                out.open_close = open_close.as_bool().unwrap_or(false);
            }
            match opts.get("save") {
                None => out.save = true,
                Some(Value::Null) => out.save = false,
                Some(raw) => match serde_json::from_value::<
                    lsp_types::TextDocumentSyncSaveOptions,
                >(raw.clone())
                {
                    Ok(lsp_types::TextDocumentSyncSaveOptions::Supported(enabled)) => {
                        out.save = enabled;
                    }
                    Ok(lsp_types::TextDocumentSyncSaveOptions::SaveOptions(save_options)) => {
                        out.save = true;
                        out.save_include_text =
                            save_options.include_text.unwrap_or(false);
                    }
                    Err(_) => out.save = true,
                },
            }
        }
        _ => {}
    }
}

fn apply_sync_typed(
    out: &mut ServerCapabilities,
    sync: &lsp_types::TextDocumentSyncCapability,
) {
    match sync {
        lsp_types::TextDocumentSyncCapability::Kind(kind) => {
            out.sync_kind = sync_kind_from_lsp(*kind);
            out.open_close = true;
            out.save = true;
        }
        lsp_types::TextDocumentSyncCapability::Options(options) => {
            out.sync_kind = options
                .change
                .map(sync_kind_from_lsp)
                .unwrap_or(TextDocumentSyncKind::Incremental);
            out.open_close = options.open_close.unwrap_or(true);
            match &options.save {
                None => out.save = true,
                Some(lsp_types::TextDocumentSyncSaveOptions::Supported(enabled)) => {
                    out.save = *enabled;
                }
                Some(lsp_types::TextDocumentSyncSaveOptions::SaveOptions(save_options)) => {
                    out.save = true;
                    out.save_include_text = save_options.include_text.unwrap_or(false);
                }
            }
        }
    }
}

impl ServerCapabilities {
    pub fn parse(caps: Option<&Value>) -> Self {
        let Some(Value::Object(map)) = caps else {
            return Self::default();
        };
        let raw_value = Value::Object(map.clone());
        match serde_json::from_value::<lsp_types::ServerCapabilities>(raw_value) {
            Ok(typed) => Self::from_lsp(&typed, caps),
            Err(_) => Self::from_raw_fallback(map),
        }
    }

    fn from_lsp(typed: &lsp_types::ServerCapabilities, raw: Option<&Value>) -> Self {
        let mut out = Self::default();
        let map = raw.and_then(Value::as_object);
        out.file_operations = parse_file_operations(map);
        if let Some(map) = map {
            if let Some(sync) = map.get("textDocumentSync") {
                apply_sync_raw(&mut out, sync);
            }
        } else if let Some(sync) = &typed.text_document_sync {
            apply_sync_typed(&mut out, sync);
        }
        out.completion = completion_capability(
            typed.completion_provider.as_ref(),
            map.unwrap_or(&serde_json::Map::new()),
        );
        out.signature_help = signature_help_capability(
            typed.signature_help_provider.as_ref(),
            map.unwrap_or(&serde_json::Map::new()),
        );
        out.on_type_formatting = on_type_formatting_capability(
            typed.document_on_type_formatting_provider.as_ref(),
            map.unwrap_or(&serde_json::Map::new()),
        );
        out.hover = typed
            .hover_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(provider, lsp_types::HoverProviderCapability::Simple(false))
            });
        out.definition = typed.definition_provider.as_ref().map_or(true, |provider| {
            !matches!(provider, lsp_types::OneOf::Left(false))
        });
        out.references = typed.references_provider.as_ref().map_or(true, |provider| {
            !matches!(provider, lsp_types::OneOf::Left(false))
        });
        out.document_symbol = typed
            .document_symbol_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(provider, lsp_types::OneOf::Left(false))
            });
        out.workspace_symbol = typed
            .workspace_symbol_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(provider, lsp_types::OneOf::Left(false))
            });
        out.formatting = typed
            .document_formatting_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(provider, lsp_types::OneOf::Left(false))
            });
        out.range_formatting = typed
            .document_range_formatting_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(provider, lsp_types::OneOf::Left(false))
            });
        out.rename = typed.rename_provider.as_ref().map_or(true, |provider| {
            !matches!(provider, lsp_types::OneOf::Left(false))
        });
        out.code_action = typed
            .code_action_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(
                    provider,
                    lsp_types::CodeActionProviderCapability::Simple(false)
                )
            });
        out.code_action_resolve = typed
            .code_action_provider
            .as_ref()
            .and_then(|provider| match provider {
                lsp_types::CodeActionProviderCapability::Options(options) => {
                    options.resolve_provider
                }
                _ => None,
            })
            .unwrap_or_else(|| {
                provider_object_flag(
                    map.and_then(|map| map.get("codeActionProvider")),
                    "resolveProvider",
                )
            });
        out.execute_command = typed.execute_command_provider.is_some()
            || map.is_none_or(|m| capability_key_enabled(m, "executeCommandProvider"));
        out.document_highlight = typed
            .document_highlight_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(provider, lsp_types::OneOf::Left(false))
            });
        out.document_link = typed.document_link_provider.is_some()
            || map.is_none_or(|m| capability_key_enabled(m, "documentLinkProvider"));
        out.document_color = typed
            .color_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(provider, lsp_types::ColorProviderCapability::Simple(false))
            });
        out.selection_range = typed
            .selection_range_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(
                    provider,
                    lsp_types::SelectionRangeProviderCapability::Simple(false)
                )
            });
        out.folding_range = typed
            .folding_range_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(
                    provider,
                    lsp_types::FoldingRangeProviderCapability::Simple(false)
                )
            });
        out.linked_editing = typed
            .linked_editing_range_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(
                    provider,
                    lsp_types::LinkedEditingRangeServerCapabilities::Simple(false)
                )
            });
        out.call_hierarchy = typed
            .call_hierarchy_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(
                    provider,
                    lsp_types::CallHierarchyServerCapability::Simple(false)
                )
            });
        // `lsp_types::ServerCapabilities` has no type-hierarchy provider field,
        // so gate on the raw capability key (permissive unless explicitly false).
        out.type_hierarchy = map.is_none_or(|map| capability_key_enabled(map, "typeHierarchyProvider"));
        out.semantic_tokens = semantic_tokens_capability(
            map.and_then(|map| map.get("semanticTokensProvider")),
        );
        out.inlay_hint = typed
            .inlay_hint_provider
            .as_ref()
            .map_or(true, |provider| {
                !matches!(provider, lsp_types::OneOf::Left(false))
            });
        out.inlay_hint_resolve = provider_object_flag(
            map.and_then(|map| map.get("inlayHintProvider")),
            "resolveProvider",
        );
        out.code_lens = typed.code_lens_provider.is_some()
            || map.is_none_or(|m| capability_key_enabled(m, "codeLensProvider"));
        out.code_lens_resolve = typed
            .code_lens_provider
            .and_then(|provider| provider.resolve_provider)
            .unwrap_or_else(|| {
                provider_object_flag(
                    map.and_then(|map| map.get("codeLensProvider")),
                    "resolveProvider",
                )
            });
        out
    }

    fn from_raw_fallback(map: &serde_json::Map<String, Value>) -> Self {
        let mut out = Self::default();
        out.file_operations = parse_file_operations(Some(map));
        if let Some(sync) = map.get("textDocumentSync") {
            apply_sync_raw(&mut out, sync);
        }
        out.completion = completion_capability(None, map);
        out.signature_help = signature_help_capability(None, map);
        out.on_type_formatting = on_type_formatting_capability(None, map);
        out.hover = typed_bool_capability::<lsp_types::HoverProviderCapability>(
            map.get("hoverProvider"),
            |provider| {
                !matches!(provider, lsp_types::HoverProviderCapability::Simple(false))
            },
        );
        out.definition =
            typed_oneof_bool_capability::<lsp_types::DefinitionOptions>(map.get("definitionProvider"));
        out.references =
            typed_oneof_bool_capability::<lsp_types::ReferencesOptions>(map.get("referencesProvider"));
        out.document_symbol = typed_oneof_bool_capability::<lsp_types::DocumentSymbolOptions>(
            map.get("documentSymbolProvider"),
        );
        out.workspace_symbol = typed_oneof_bool_capability::<lsp_types::WorkspaceSymbolOptions>(
            map.get("workspaceSymbolProvider"),
        );
        out.formatting = typed_oneof_bool_capability::<lsp_types::DocumentFormattingOptions>(
            map.get("documentFormattingProvider"),
        );
        out.range_formatting =
            typed_oneof_bool_capability::<lsp_types::DocumentRangeFormattingOptions>(
                map.get("documentRangeFormattingProvider"),
            );
        out.rename =
            typed_oneof_bool_capability::<lsp_types::RenameOptions>(map.get("renameProvider"));
        out.code_action = typed_bool_capability::<lsp_types::CodeActionProviderCapability>(
            map.get("codeActionProvider"),
            |provider| {
                !matches!(
                    provider,
                    lsp_types::CodeActionProviderCapability::Simple(false)
                )
            },
        );
        out.code_action_resolve =
            provider_object_flag(map.get("codeActionProvider"), "resolveProvider");
        out.execute_command = typed_bool_capability::<lsp_types::ExecuteCommandOptions>(
            map.get("executeCommandProvider"),
            |_| true,
        );
        out.document_highlight =
            typed_oneof_bool_capability::<lsp_types::DocumentHighlightOptions>(
                map.get("documentHighlightProvider"),
            );
        out.document_link = typed_bool_capability::<lsp_types::DocumentLinkOptions>(
            map.get("documentLinkProvider"),
            |_| true,
        );
        out.document_color = typed_bool_capability::<lsp_types::ColorProviderCapability>(
            map.get("colorProvider"),
            |provider| {
                !matches!(provider, lsp_types::ColorProviderCapability::Simple(false))
            },
        );
        out.selection_range =
            typed_bool_capability::<lsp_types::SelectionRangeProviderCapability>(
                map.get("selectionRangeProvider"),
                |provider| {
                    !matches!(
                        provider,
                        lsp_types::SelectionRangeProviderCapability::Simple(false)
                    )
                },
            );
        out.folding_range =
            typed_bool_capability::<lsp_types::FoldingRangeProviderCapability>(
                map.get("foldingRangeProvider"),
                |provider| {
                    !matches!(
                        provider,
                        lsp_types::FoldingRangeProviderCapability::Simple(false)
                    )
                },
            );
        out.linked_editing =
            typed_bool_capability::<lsp_types::LinkedEditingRangeServerCapabilities>(
                map.get("linkedEditingRangeProvider"),
                |provider| {
                    !matches!(
                        provider,
                        lsp_types::LinkedEditingRangeServerCapabilities::Simple(false)
                    )
                },
            );
        out.call_hierarchy = typed_bool_capability::<lsp_types::CallHierarchyServerCapability>(
            map.get("callHierarchyProvider"),
            |provider| {
                !matches!(
                    provider,
                    lsp_types::CallHierarchyServerCapability::Simple(false)
                )
            },
        );
        out.type_hierarchy = capability_key_enabled(map, "typeHierarchyProvider");
        out.semantic_tokens = semantic_tokens_capability(map.get("semanticTokensProvider"));
        out.inlay_hint = typed_bool_capability::<lsp_types::OneOf<bool, lsp_types::InlayHintServerCapabilities>>(
            map.get("inlayHintProvider"),
            |provider| !matches!(provider, lsp_types::OneOf::Left(false)),
        );
        out.inlay_hint_resolve = provider_object_flag(
            map.get("inlayHintProvider"),
            "resolveProvider",
        );
        out.code_lens = typed_bool_capability::<lsp_types::CodeLensOptions>(
            map.get("codeLensProvider"),
            |_| true,
        );
        out.code_lens_resolve = provider_object_flag(
            map.get("codeLensProvider"),
            "resolveProvider",
        );
        out
    }

    pub fn supports_trigger(&self, provider: &ProviderCapability, trigger: &str) -> bool {
        if !provider.enabled {
            return false;
        }
        if provider.trigger_characters.is_empty() {
            return true;
        }
        provider
            .trigger_characters
            .iter()
            .any(|candidate| candidate == trigger || candidate.ends_with(trigger))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LspRequestTag {
    Completion { path: PathBuf, pos: Position, version: u64, auto: bool },
    CompletionResolve {
        path: PathBuf,
        version: u64,
        state_id: u64,
        item_index: usize,
        label: String,
    },
    Hover { path: PathBuf, pos: Position, version: u64 },
    Definition { path: PathBuf, pos: Position, version: u64 },
    Formatting { path: PathBuf, save_after: bool, version: u64 },
    RangeFormatting { path: PathBuf, version: u64 },
    DocumentSymbol { path: PathBuf, version: u64 },
    SignatureHelp { path: PathBuf, pos: Position, version: u64 },
    Rename {
        path: PathBuf,
        pos: LspPosition,
        new_name: String,
        version: u64,
    },
    References {
        path: PathBuf,
        pos: LspPosition,
        version: u64,
    },
    CodeAction {
        path: PathBuf,
        pos: LspPosition,
        version: u64,
    },
    CodeActionResolve {
        path: PathBuf,
        version: u64,
    },
    DocumentHighlight {
        path: PathBuf,
        version: u64,
        pos: Position,
    },
    DocumentLink {
        path: PathBuf,
        version: u64,
    },
    OnTypeFormatting {
        path: PathBuf,
        pos: LspPosition,
        version: u64,
    },
    SelectionRange {
        path: PathBuf,
        pos: LspPosition,
        version: u64,
    },
    LinkedEditingRange {
        path: PathBuf,
        pos: Position,
        version: u64,
    },
    PrepareCallHierarchy {
        path: PathBuf,
        version: u64,
        generation: u64,
    },
    PrepareTypeHierarchy {
        path: PathBuf,
        version: u64,
        generation: u64,
    },
    CallHierarchyIncoming {
        generation: u64,
    },
    CallHierarchyOutgoing {
        generation: u64,
    },
    TypeHierarchySupertypes {
        generation: u64,
    },
    TypeHierarchySubtypes {
        generation: u64,
    },
    WorkspaceSymbol {
        query: String,
        generation: u64,
    },
    DocumentColor {
        path: PathBuf,
        version: u64,
    },
    FoldingRange {
        path: PathBuf,
        version: u64,
    },
    SemanticTokens {
        path: PathBuf,
        version: u64,
    },
    SemanticTokensDelta {
        path: PathBuf,
        version: u64,
        previous_result_id: String,
    },
    InlayHints {
        path: PathBuf,
        version: u64,
    },
    InlayHintResolve {
        path: PathBuf,
        version: u64,
    },
    CodeLenses {
        path: PathBuf,
        version: u64,
    },
    CodeLensResolve {
        path: PathBuf,
        version: u64,
        index: usize,
    },
    ColorPresentation {
        path: PathBuf,
        range: LspRange,
        version: u64,
    },
    ExecuteCommand {
        command: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LspRefreshKind {
    SemanticTokens,
    InlayHints,
    CodeLenses,
    FoldingRanges,
}

#[derive(Clone, Debug)]
pub enum LspEvent {
    Started { client: LspClient },
    Failed { error: String },
    Initialized,
    Response {
        tag: LspRequestTag,
        result: Result<Value, String>,
    },
    Diagnostics {
        path: PathBuf,
        diagnostics: Vec<Diagnostic>,
    },
    Log {
        level: i64,
        message: String,
    },
    Refresh {
        kind: LspRefreshKind,
    },
    /// Server-initiated `workspace/applyEdit`. The workbench applies the edit
    /// asynchronously and answers the request through `LspClient::respond`.
    ApplyWorkspaceEdit {
        id: RequestId,
        edit: WorkspaceEdit,
    },
    Exited { code: Option<i32> },
}

// ==========================================================================
// Protocol types

pub use lsp_types::{Position as LspPosition, Range as LspRange, TextEdit};

fn enum_number<T: Serialize>(value: &T) -> Option<u64> {
    serde_json::to_value(value).ok().and_then(|v| v.as_u64())
}

fn enum_u32<T: Serialize>(value: &T) -> Option<u32> {
    enum_number(value).and_then(|n| u32::try_from(n).ok())
}

fn enum_u8<T: Serialize>(value: &T) -> Option<u8> {
    enum_number(value).and_then(|n| u8::try_from(n).ok())
}

/// Normalize a few legacy payload shapes that predate strict `lsp_types`
/// deserialization (missing `MarkupContent.kind`, `LocationLink` ranges).
fn normalize_lsp_value(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                normalize_lsp_value(item);
            }
        }
        Value::Object(map) => {
            let needs_markup_kind = matches!(map.get("value"), Some(Value::String(_)))
                && !map.contains_key("kind")
                && !map.contains_key("language");
            if needs_markup_kind {
                map.insert("kind".into(), Value::String("plaintext".into()));
            }
            if map.contains_key("targetUri") {
                let selection = map.get("targetSelectionRange").cloned();
                let range = map.get("targetRange").cloned();
                if !map.contains_key("targetRange") {
                    if let Some(selection) = selection {
                        map.insert("targetRange".into(), selection);
                    }
                }
                if !map.contains_key("targetSelectionRange") {
                    if let Some(range) = range {
                        map.insert("targetSelectionRange".into(), range);
                    }
                }
            }
            for child in map.values_mut() {
                normalize_lsp_value(child);
            }
        }
        _ => {}
    }
}

fn deserialize_lsp<T: DeserializeOwned>(value: &Value) -> Option<T> {
    if let Ok(parsed) = serde_json::from_value::<T>(value.clone()) {
        return Some(parsed);
    }
    let mut normalized = value.clone();
    normalize_lsp_value(&mut normalized);
    serde_json::from_value::<T>(normalized).ok()
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Diagnostic {
    pub range: LspRange,
    pub severity: Option<u8>,
    pub code: Option<Value>,
    pub source: Option<String>,
    pub message: String,
    pub tags: Option<Vec<u8>>,
}

impl From<lsp_types::Diagnostic> for Diagnostic {
    fn from(diagnostic: lsp_types::Diagnostic) -> Self {
        Self {
            range: diagnostic.range,
            severity: diagnostic
                .severity
                .as_ref()
                .and_then(enum_u8),
            code: diagnostic
                .code
                .as_ref()
                .and_then(|code| serde_json::to_value(code).ok()),
            source: diagnostic.source,
            message: diagnostic.message,
            tags: diagnostic.tags.map(|tags| {
                tags.iter()
                    .filter_map(enum_u8)
                    .collect::<Vec<u8>>()
            }),
        }
    }
}

impl Diagnostic {
    /// 1 = Error, 2 = Warning, 3 = Information, 4 = Hint (missing defaults to error).
    pub fn severity_code(&self) -> u8 {
        self.severity.unwrap_or(1).clamp(1, 4)
    }

    pub fn code_text(&self) -> Option<String> {
        self.code.as_ref().and_then(|c| match c {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
    }

    pub fn is_error(&self) -> bool {
        self.severity_code() == 1
    }

    pub fn is_warning(&self) -> bool {
        self.severity_code() == 2
    }

    /// Serialize as an LSP `Diagnostic` object for `textDocument/codeAction`
    /// context, omitting unset optional fields.
    pub fn to_lsp_json(&self) -> Value {
        let severity = self.severity.and_then(|severity| {
            serde_json::from_value::<lsp_types::DiagnosticSeverity>(json!(severity)).ok()
        });
        let code = self.code.as_ref().and_then(|code| {
            serde_json::from_value::<lsp_types::NumberOrString>(code.clone()).ok()
        });
        let tags = self.tags.as_ref().map(|tags| {
            tags.iter()
                .filter_map(|tag| {
                    serde_json::from_value::<lsp_types::DiagnosticTag>(json!(tag)).ok()
                })
                .collect::<Vec<_>>()
        });
        let diagnostic = lsp_types::Diagnostic {
            range: self.range,
            severity,
            code,
            code_description: None,
            source: self.source.clone(),
            message: self.message.clone(),
            related_information: None,
            tags,
            data: None,
        };
        serde_json::to_value(diagnostic).unwrap_or(Value::Null)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionCommand {
    pub title: String,
    pub command: String,
    pub arguments: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionTextEdit {
    pub insert_range: LspRange,
    pub replace_range: Option<LspRange>,
    pub new_text: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CompletionItem {
    pub label: String,
    pub label_detail: String,
    pub label_description: String,
    pub detail: String,
    pub insert_text: String,
    pub filter_text: String,
    pub sort_text: String,
    pub kind: Option<u32>,
    pub documentation: String,
    pub text_edit: Option<CompletionTextEdit>,
    pub additional_text_edits: Vec<TextEdit>,
    pub command: Option<CompletionCommand>,
    /// `lsp_types::InsertTextFormat`: 1 plain text, 2 snippet.
    pub insert_text_format: u32,
    pub commit_characters: Vec<String>,
    pub preselected: bool,
    pub deprecated: bool,
    pub tags: Vec<u32>,
    /// Opaque resolve payload echoed back to `completionItem/resolve`.
    pub data: Option<Value>,
    pub resolved: bool,
    pub resolve_pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspLocation {
    pub path: PathBuf,
    pub range: LspRange,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureParameter {
    pub label: String,
    /// Character range of the label inside the signature label, when known.
    pub label_range: Option<(usize, usize)>,
    pub documentation: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureInformation {
    pub label: String,
    pub documentation: String,
    pub parameters: Vec<SignatureParameter>,
    pub active_parameter: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureHelpData {
    pub signatures: Vec<SignatureInformation>,
    pub active_signature: usize,
    pub active_parameter: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceOperationKind {
    Create,
    Rename,
    Delete,
}

/// One file resource operation from `WorkspaceEdit.documentChanges`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceOperation {
    pub kind: ResourceOperationKind,
    /// Target file for create/delete, or the old file for rename.
    pub path: PathBuf,
    /// Destination path for rename.
    pub new_path: Option<PathBuf>,
    pub overwrite: bool,
    pub ignore_if_exists: bool,
    pub ignore_if_not_exists: bool,
    pub recursive: bool,
}

/// Parsed `WorkspaceEdit`: edits grouped by target file, first-seen order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceEdit {
    pub files: Vec<(PathBuf, Vec<TextEdit>)>,
    /// Versions supplied by `documentChanges` `TextDocumentEdit`s.
    pub versions: HashMap<PathBuf, u64>,
    pub resource_operations: Vec<ResourceOperation>,
}

impl WorkspaceEdit {
    pub fn edit_count(&self) -> usize {
        self.files.iter().map(|(_, edits)| edits.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.edit_count() == 0 && self.resource_operations.is_empty()
    }
}

fn add_workspace_file_edits(out: &mut WorkspaceEdit, path: PathBuf, edits: Vec<TextEdit>) {
    if edits.is_empty() {
        return;
    }
    if let Some((_, existing)) = out.files.iter_mut().find(|(p, _)| p == &path) {
        existing.extend(edits);
    } else {
        out.files.push((path, edits));
    }
}

fn resource_operation_from_lsp(op: &lsp_types::ResourceOp) -> Option<ResourceOperation> {
    match op {
        lsp_types::ResourceOp::Create(create) => {
            let path = path_from_lsp_uri(&create.uri)?;
            let options = create.options.as_ref();
            Some(ResourceOperation {
                kind: ResourceOperationKind::Create,
                path,
                new_path: None,
                overwrite: options.and_then(|o| o.overwrite).unwrap_or(false),
                ignore_if_exists: options.and_then(|o| o.ignore_if_exists).unwrap_or(false),
                ignore_if_not_exists: false,
                recursive: false,
            })
        }
        lsp_types::ResourceOp::Rename(rename) => {
            let path = path_from_lsp_uri(&rename.old_uri)?;
            let new_path = path_from_lsp_uri(&rename.new_uri)?;
            let options = rename.options.as_ref();
            Some(ResourceOperation {
                kind: ResourceOperationKind::Rename,
                path,
                new_path: Some(new_path),
                overwrite: options.and_then(|o| o.overwrite).unwrap_or(false),
                ignore_if_exists: options.and_then(|o| o.ignore_if_exists).unwrap_or(false),
                ignore_if_not_exists: false,
                recursive: false,
            })
        }
        lsp_types::ResourceOp::Delete(delete) => {
            let path = path_from_lsp_uri(&delete.uri)?;
            let options = delete.options.as_ref();
            Some(ResourceOperation {
                kind: ResourceOperationKind::Delete,
                path,
                new_path: None,
                overwrite: false,
                ignore_if_exists: false,
                ignore_if_not_exists: options
                    .and_then(|o| o.ignore_if_not_exists)
                    .unwrap_or(false),
                recursive: options.and_then(|o| o.recursive).unwrap_or(false),
            })
        }
    }
}

fn apply_lsp_text_document_edit(
    out: &mut WorkspaceEdit,
    edit: &lsp_types::TextDocumentEdit,
) {
    let Some(path) = path_from_lsp_uri(&edit.text_document.uri) else {
        return;
    };
    if let Some(version) = edit
        .text_document
        .version
        .and_then(|version| u64::try_from(version).ok())
    {
        out.versions.insert(path.clone(), version);
    }
    let edits = edit
        .edits
        .iter()
        .map(|edit| match edit {
            lsp_types::OneOf::Left(text_edit) => text_edit.clone(),
            lsp_types::OneOf::Right(annotated) => annotated.text_edit.clone(),
        })
        .collect();
    add_workspace_file_edits(out, path, edits);
}

fn convert_lsp_workspace_edit(edit: &lsp_types::WorkspaceEdit) -> WorkspaceEdit {
    let mut out = WorkspaceEdit::default();
    if let Some(document_changes) = &edit.document_changes {
        match document_changes {
            lsp_types::DocumentChanges::Edits(edits) => {
                for edit in edits {
                    apply_lsp_text_document_edit(&mut out, edit);
                }
            }
            lsp_types::DocumentChanges::Operations(operations) => {
                for operation in operations {
                    match operation {
                        lsp_types::DocumentChangeOperation::Op(resource) => {
                            if let Some(op) = resource_operation_from_lsp(resource) {
                                out.resource_operations.push(op);
                            }
                        }
                        lsp_types::DocumentChangeOperation::Edit(edit) => {
                            apply_lsp_text_document_edit(&mut out, edit);
                        }
                    }
                }
            }
        }
    } else if let Some(changes) = &edit.changes {
        let mut entries: Vec<_> = changes.iter().collect();
        entries.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        for (uri, edits) in entries {
            let Some(path) = path_from_lsp_uri(uri) else {
                continue;
            };
            add_workspace_file_edits(&mut out, path, edits.clone());
        }
    }
    out
}

fn parse_workspace_edit_fallback(result: &Value) -> WorkspaceEdit {
    let mut out = WorkspaceEdit::default();

    fn add_raw_edits(out: &mut WorkspaceEdit, path: PathBuf, raw: &Value) {
        let Some(list) = raw.as_array() else {
            return;
        };
        let edits: Vec<TextEdit> = list
            .iter()
            .filter_map(|v| serde_json::from_value::<lsp_types::TextEdit>(v.clone()).ok())
            .collect();
        add_workspace_file_edits(out, path, edits);
    }

    fn add_raw_text_document_edit(out: &mut WorkspaceEdit, change: &Value) {
        let Some(uri) = change
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
        else {
            return;
        };
        let Some(path) = path_from_uri(uri) else {
            return;
        };
        if let Some(version) = change
            .pointer("/textDocument/version")
            .and_then(Value::as_u64)
        {
            out.versions.insert(path.clone(), version);
        }
        if let Some(raw) = change.get("edits") {
            add_raw_edits(out, path, raw);
        }
    }

    if let Some(doc_changes) = result.get("documentChanges").and_then(|v| v.as_array()) {
        for change in doc_changes {
            if let Ok(operation) =
                serde_json::from_value::<lsp_types::DocumentChangeOperation>(change.clone())
            {
                match operation {
                    lsp_types::DocumentChangeOperation::Op(resource) => {
                        if let Some(op) = resource_operation_from_lsp(&resource) {
                            out.resource_operations.push(op);
                        }
                    }
                    lsp_types::DocumentChangeOperation::Edit(edit) => {
                        apply_lsp_text_document_edit(&mut out, &edit);
                    }
                }
                continue;
            }
            if let Ok(resource) = serde_json::from_value::<lsp_types::ResourceOp>(change.clone()) {
                if let Some(op) = resource_operation_from_lsp(&resource) {
                    out.resource_operations.push(op);
                }
                continue;
            }
            add_raw_text_document_edit(&mut out, change);
        }
    } else if let Some(changes) = result.get("changes").and_then(|v| v.as_object()) {
        let mut entries: Vec<_> = changes.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (uri, raw) in entries {
            let Some(path) = path_from_uri(uri) else {
                continue;
            };
            add_raw_edits(&mut out, path, raw);
        }
    }
    out
}

/// Parse a `WorkspaceEdit`, accepting `changes` (URI map) and
/// `documentChanges` (`TextDocumentEdit[]` plus resource operations). When a
/// `documentChanges` array is present it is authoritative and `changes` is
/// ignored, matching the protocol.
pub fn parse_workspace_edit(result: &Value) -> WorkspaceEdit {
    match serde_json::from_value::<lsp_types::WorkspaceEdit>(result.clone()) {
        Ok(edit) => convert_lsp_workspace_edit(&edit),
        Err(_) => parse_workspace_edit_fallback(result),
    }
}

/// Parsed LSP `CodeAction` (or bare `Command` entry in the result array).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeAction {
    pub title: String,
    pub kind: Option<String>,
    pub is_preferred: bool,
    pub edit: Option<WorkspaceEdit>,
    pub command: Option<(String, Vec<Value>)>,
    pub data: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyCodeAction {
    title: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    is_preferred: bool,
    #[serde(default)]
    edit: Option<Value>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    arguments: Option<Vec<Value>>,
}

fn command_payload(command: &lsp_types::Command) -> (String, Vec<Value>) {
    (
        command.command.clone(),
        command.arguments.clone().unwrap_or_default(),
    )
}

fn convert_code_action_or_command(
    raw_item: &Value,
    action: lsp_types::CodeActionOrCommand,
) -> Option<CodeAction> {
    match action {
        lsp_types::CodeActionOrCommand::Command(command) => {
            let kind = raw_item
                .get("kind")
                .and_then(Value::as_str)
                .map(str::to_string);
            let is_preferred = raw_item
                .get("isPreferred")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let edit = raw_item
                .get("edit")
                .filter(|v| v.is_object())
                .map(parse_workspace_edit);
            Some(CodeAction {
                title: command.title.clone(),
                kind,
                is_preferred,
                edit,
                command: Some(command_payload(&command)),
                data: raw_item
                    .get("data")
                    .filter(|value| !value.is_null())
                    .cloned(),
            })
        }
        lsp_types::CodeActionOrCommand::CodeAction(action) => {
            let edit = action.edit.as_ref().map(convert_lsp_workspace_edit);
            let command = action.command.as_ref().map(command_payload);
            let data = action.data.clone();
            if edit.is_none() && command.is_none() && data.is_none() {
                return None;
            }
            Some(CodeAction {
                title: action.title,
                kind: action.kind.as_ref().map(|kind| kind.as_str().to_string()),
                is_preferred: action.is_preferred.unwrap_or(false),
                edit,
                command,
                data,
            })
        }
    }
}

fn convert_legacy_code_action(action: LegacyCodeAction) -> Option<CodeAction> {
    let LegacyCodeAction {
        title,
        kind,
        is_preferred,
        edit,
        command,
        arguments,
    } = action;
    let edit = edit
        .filter(|v| v.is_object())
        .map(|value| parse_workspace_edit(&value));
    let command = command.map(|name| (name, arguments.unwrap_or_default()));
    if edit.is_none() && command.is_none() {
        return None;
    }
    Some(CodeAction {
        title,
        kind,
        is_preferred,
        edit,
        command,
        data: None,
    })
}

fn parse_code_action_fallback(item: &Value) -> Option<CodeAction> {
    let title = item.get("title").and_then(|v| v.as_str())?;
    let kind = item
        .get("kind")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let is_preferred = item
        .get("isPreferred")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let edit = item
        .get("edit")
        .filter(|v| v.is_object())
        .map(parse_workspace_edit);
    let command = item.get("command").and_then(|cmd| {
        if let Some(name) = cmd.as_str() {
            let arguments = item
                .get("arguments")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            Some((name.to_string(), arguments))
        } else {
            let name = cmd.get("command").and_then(|v| v.as_str())?.to_string();
            let arguments = cmd
                .get("arguments")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            Some((name, arguments))
        }
    });
    let data = item
        .get("data")
        .filter(|value| !value.is_null())
        .cloned();
    if edit.is_none() && command.is_none() && data.is_none() {
        return None;
    }
    Some(CodeAction {
        title: title.to_string(),
        kind,
        is_preferred,
        edit,
        command,
        data,
    })
}

pub fn parse_code_action(item: &Value) -> Option<CodeAction> {
    match serde_json::from_value::<lsp_types::CodeActionOrCommand>(item.clone()) {
        Ok(action) => convert_code_action_or_command(item, action),
        Err(_) => match serde_json::from_value::<LegacyCodeAction>(item.clone()) {
            Ok(legacy) => convert_legacy_code_action(legacy),
            Err(_) => parse_code_action_fallback(item),
        },
    }
}

/// Parse `textDocument/codeAction` results; actions with an edit, command, or
/// resolve data are retained.
pub fn parse_code_actions(result: &Value) -> Vec<CodeAction> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items.iter().filter_map(parse_code_action).collect()
}

pub fn completion_kind_label(kind: Option<u32>) -> &'static str {
    match kind {
        Some(2) => "method",
        Some(3) => "function",
        Some(4) => "constructor",
        Some(5) => "field",
        Some(6) => "variable",
        Some(7) => "class",
        Some(8) => "interface",
        Some(9) => "module",
        Some(10) => "property",
        Some(12) => "value",
        Some(13) => "enum",
        Some(14) => "keyword",
        Some(15) => "snippet",
        Some(21) => "constant",
        Some(22) => "struct",
        Some(23) => "event",
        Some(25) => "type parameter",
        _ => "",
    }
}

// ==========================================================================
// URI helpers

fn percent_encode_path(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        let ok = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~');
        if ok {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", b));
        }
    }
    out
}

pub fn uri_from_path(path: &Path) -> lsp_types::Uri {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let abs = abs.canonicalize().unwrap_or(abs);
    let mut encoded = percent_encode_path(abs.to_string_lossy().as_bytes());
    if !encoded.starts_with('/') {
        encoded.insert(0, '/');
    }
    let raw = format!("file://{encoded}");
    raw.parse::<lsp_types::Uri>()
        .unwrap_or_else(|_| "file:///".parse::<lsp_types::Uri>().expect("static file URI is valid"))
}

pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn path_from_lsp_uri(uri: &lsp_types::Uri) -> Option<PathBuf> {
    let scheme = uri.scheme()?;
    if !scheme.eq_lowercase("file") {
        return None;
    }
    let authority = uri.authority().map(|authority| authority.as_str()).unwrap_or("");
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let decoded = percent_decode(uri.path().as_str());
    if decoded.is_empty() {
        return None;
    }
    Some(PathBuf::from(decoded))
}

pub fn path_from_uri(uri: &str) -> Option<PathBuf> {
    let parsed: lsp_types::Uri = uri.parse().ok()?;
    path_from_lsp_uri(&parsed)
}

// ==========================================================================
// Parsers

pub fn parse_diagnostics(params: &Value) -> Option<(PathBuf, Vec<Diagnostic>)> {
    if let Some(params) = deserialize_lsp::<lsp_types::PublishDiagnosticsParams>(params) {
        if let Some(path) = path_from_lsp_uri(&params.uri) {
            return Some((
                path,
                params.diagnostics.into_iter().map(Diagnostic::from).collect(),
            ));
        }
    }
    let uri = params.get("uri")?.as_str()?;
    let path = path_from_uri(uri)?;
    let list = params.get("diagnostics")?.as_array()?;
    let diagnostics = list
        .iter()
        .filter_map(|v| deserialize_lsp::<lsp_types::Diagnostic>(v).map(Diagnostic::from))
        .collect();
    Some((path, diagnostics))
}

fn documentation_value_text(documentation: lsp_types::Documentation) -> String {
    match documentation {
        lsp_types::Documentation::String(text) => text,
        lsp_types::Documentation::MarkupContent(content) => content.value,
    }
}

const LSP_TRUNCATION_MARKER: &str = "… [truncated]";
pub(crate) const MAX_COMPLETION_ITEMS: usize = 4096;
const MAX_COMPLETION_LABEL_BYTES: usize = 1024;
const MAX_COMPLETION_LABEL_DETAIL_BYTES: usize = 1024;
const MAX_COMPLETION_DETAIL_BYTES: usize = 8 * 1024;
const MAX_COMPLETION_SORT_TEXT_BYTES: usize = 1024;
const MAX_COMPLETION_TEXT_BYTES: usize = 64 * 1024;
const MAX_COMPLETION_DATA_BYTES: usize = 64 * 1024;
const MAX_COMPLETION_EDIT_COUNT: usize = 64;
const MAX_COMPLETION_COMMIT_CHARS: usize = 64;
const MAX_COMPLETION_TAGS: usize = 32;
const MAX_COMPLETION_COMMAND_TEXT_BYTES: usize = 4096;
const MAX_COMPLETION_COMMAND_ARGS: usize = 64;
const MAX_COMPLETION_COMMAND_ARGS_BYTES: usize = 16 * 1024;
const MAX_HOVER_BYTES: usize = 64 * 1024;
const MAX_HOVER_PARTS: usize = 64;
const MAX_SYMBOLS: usize = 4096;
const MAX_SYMBOL_NAME_BYTES: usize = 1024;
const MAX_SYMBOL_DETAIL_BYTES: usize = 1024;

/// Truncate untrusted server text to a byte budget on a UTF-8 boundary.
fn truncate_lsp_string(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let marker = LSP_TRUNCATION_MARKER;
    if max_bytes <= marker.len() {
        text.truncate(
            text.char_indices()
                .take_while(|(idx, ch)| idx + ch.len_utf8() <= max_bytes)
                .last()
                .map(|(idx, ch)| idx + ch.len_utf8())
                .unwrap_or(0),
        );
        return text;
    }
    let mut end = max_bytes.saturating_sub(marker.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(marker);
    text
}

fn bound_json_arguments(
    args: Vec<Value>,
    max_items: usize,
    max_bytes: usize,
) -> Vec<Value> {
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    for arg in args.into_iter().take(max_items) {
        let len = serde_json::to_string(&arg)
            .map(|text| text.len())
            .unwrap_or(usize::MAX);
        if bytes.saturating_add(len) > max_bytes {
            break;
        }
        bytes = bytes.saturating_add(len);
        kept.push(arg);
    }
    kept
}

fn bound_text_edit(mut edit: TextEdit) -> TextEdit {
    edit.new_text = truncate_lsp_string(edit.new_text, MAX_COMPLETION_TEXT_BYTES);
    edit
}

fn bound_completion_item(mut item: CompletionItem) -> CompletionItem {
    item.label = truncate_lsp_string(item.label, MAX_COMPLETION_LABEL_BYTES);
    item.label_detail =
        truncate_lsp_string(item.label_detail, MAX_COMPLETION_LABEL_DETAIL_BYTES);
    item.label_description =
        truncate_lsp_string(item.label_description, MAX_COMPLETION_LABEL_DETAIL_BYTES);
    item.detail = truncate_lsp_string(item.detail, MAX_COMPLETION_DETAIL_BYTES);
    item.insert_text = truncate_lsp_string(item.insert_text, MAX_COMPLETION_TEXT_BYTES);
    item.filter_text = truncate_lsp_string(item.filter_text, MAX_COMPLETION_TEXT_BYTES);
    item.sort_text = truncate_lsp_string(item.sort_text, MAX_COMPLETION_SORT_TEXT_BYTES);
    item.documentation =
        truncate_lsp_string(item.documentation, MAX_COMPLETION_TEXT_BYTES);
    if let Some(edit) = item.text_edit.take() {
        item.text_edit = Some(CompletionTextEdit {
            insert_range: edit.insert_range,
            replace_range: edit.replace_range,
            new_text: truncate_lsp_string(edit.new_text, MAX_COMPLETION_TEXT_BYTES),
        });
    }
    item.additional_text_edits = item
        .additional_text_edits
        .into_iter()
        .take(MAX_COMPLETION_EDIT_COUNT)
        .map(bound_text_edit)
        .collect();
    item.commit_characters = item
        .commit_characters
        .into_iter()
        .filter(|ch| !ch.is_empty())
        .take(MAX_COMPLETION_COMMIT_CHARS)
        .map(|ch| truncate_lsp_string(ch, 32))
        .collect();
    item.tags = item.tags.into_iter().take(MAX_COMPLETION_TAGS).collect();
    if let Some(data) = item.data.take() {
        let size = serde_json::to_string(&data)
            .map(|text| text.len())
            .unwrap_or(usize::MAX);
        if size <= MAX_COMPLETION_DATA_BYTES {
            item.data = Some(data);
        }
    }
    if let Some(mut command) = item.command.take() {
        command.title =
            truncate_lsp_string(command.title, MAX_COMPLETION_COMMAND_TEXT_BYTES);
        command.command =
            truncate_lsp_string(command.command, MAX_COMPLETION_COMMAND_TEXT_BYTES);
        command.arguments = bound_json_arguments(
            command.arguments,
            MAX_COMPLETION_COMMAND_ARGS,
            MAX_COMPLETION_COMMAND_ARGS_BYTES,
        );
        item.command = Some(command);
    }
    item
}

fn completion_command_from_lsp(command: lsp_types::Command) -> Option<CompletionCommand> {
    if command.command.is_empty() {
        return None;
    }
    let title = if command.title.is_empty() {
        command.command.clone()
    } else {
        command.title
    };
    Some(CompletionCommand {
        title,
        command: command.command,
        arguments: command.arguments.unwrap_or_default(),
    })
}

fn completion_text_edit_from_lsp(edit: lsp_types::CompletionTextEdit) -> CompletionTextEdit {
    match edit {
        lsp_types::CompletionTextEdit::Edit(edit) => CompletionTextEdit {
            insert_range: edit.range,
            replace_range: None,
            new_text: edit.new_text,
        },
        lsp_types::CompletionTextEdit::InsertAndReplace(edit) => CompletionTextEdit {
            insert_range: edit.insert,
            replace_range: Some(edit.replace),
            new_text: edit.new_text,
        },
    }
}

fn completion_item_from_lsp(item: lsp_types::CompletionItem) -> CompletionItem {
    let label = item.label;
    let insert_text = item
        .insert_text
        .unwrap_or_else(|| label.clone());
    let filter_text = item
        .filter_text
        .unwrap_or_else(|| label.clone());
    let kind = item.kind.as_ref().and_then(enum_u32);
    let documentation = item
        .documentation
        .map(documentation_value_text)
        .unwrap_or_default();
    let (label_detail, label_description) = item
        .label_details
        .map(|details| {
            (
                details.detail.unwrap_or_default(),
                details.description.unwrap_or_default(),
            )
        })
        .unwrap_or_default();
    let insert_text_format = item
        .insert_text_format
        .as_ref()
        .and_then(enum_u32)
        .filter(|format| *format >= 1)
        .unwrap_or(1);
    let commit_characters = item.commit_characters.unwrap_or_default();
    let tags = item
        .tags
        .unwrap_or_default()
        .iter()
        .filter_map(enum_u32)
        .collect();
    let text_edit = item.text_edit.map(completion_text_edit_from_lsp);
    let additional_text_edits = item.additional_text_edits.unwrap_or_default();
    let command = item.command.and_then(completion_command_from_lsp);
    CompletionItem {
        label,
        label_detail,
        label_description,
        detail: item.detail.unwrap_or_default(),
        insert_text,
        filter_text,
        sort_text: item.sort_text.unwrap_or_default(),
        kind,
        documentation,
        text_edit,
        additional_text_edits,
        command,
        insert_text_format,
        commit_characters,
        preselected: item.preselect.unwrap_or(false),
        deprecated: item.deprecated.unwrap_or(false),
        tags,
        data: item.data,
        resolved: false,
        resolve_pending: false,
    }
}

/// Materialize `CompletionList.itemDefaults` and legacy command shapes into a
/// plain `CompletionItem` object before typed or fallback parsing.
fn normalize_completion_item_value(
    raw: &Value,
    defaults: Option<&serde_json::Map<String, Value>>,
) -> Value {
    let mut value = raw.clone();
    if let Some(obj) = value.as_object_mut() {
        if let Some(defaults) = defaults {
            for key in ["commitCharacters", "insertTextFormat", "data"] {
                if !obj.contains_key(key) {
                    if let Some(default) = defaults.get(key) {
                        obj.insert(key.to_string(), default.clone());
                    }
                }
            }
            if !obj.contains_key("textEdit") {
                if let Some(edit_range) = defaults.get("editRange") {
                    let label = obj.get("label").and_then(Value::as_str).unwrap_or("");
                    let new_text = obj
                        .get("textEditText")
                        .and_then(Value::as_str)
                        .unwrap_or(label);
                    let is_insert_replace = edit_range
                        .as_object()
                        .is_some_and(|r| r.contains_key("insert") && r.contains_key("replace"));
                    if is_insert_replace {
                        obj.insert(
                            "textEdit".into(),
                            json!({
                                "newText": new_text,
                                "insert": edit_range.get("insert").cloned().unwrap_or(Value::Null),
                                "replace": edit_range.get("replace").cloned().unwrap_or(Value::Null),
                            }),
                        );
                    } else {
                        obj.insert(
                            "textEdit".into(),
                            json!({
                                "newText": new_text,
                                "range": edit_range.clone(),
                            }),
                        );
                    }
                }
            }
        }
        if let Some(Value::String(name)) = obj.get("command").cloned() {
            if name.is_empty() {
                obj.remove("command");
                obj.remove("arguments");
            } else {
                let arguments = obj.remove("arguments").unwrap_or_else(|| json!([]));
                obj.insert(
                    "command".into(),
                    json!({
                        "title": name,
                        "command": name,
                        "arguments": arguments,
                    }),
                );
            }
        }
    }
    value
}

fn parse_completion_item_fallback(raw: &Value) -> Option<CompletionItem> {
    let label = raw.get("label")?.as_str()?.to_string();
    let label_details = raw.get("labelDetails").and_then(Value::as_object);
    let label_detail = label_details
        .and_then(|details| details.get("detail"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let label_description = label_details
        .and_then(|details| details.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let detail = raw
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let documentation = match raw.get("documentation") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(obj)) => obj
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    };
    let insert_text = raw
        .get("insertText")
        .and_then(Value::as_str)
        .unwrap_or(&label)
        .to_string();
    let filter_text = raw
        .get("filterText")
        .and_then(Value::as_str)
        .unwrap_or(&label)
        .to_string();
    let sort_text = raw
        .get("sortText")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let kind = raw
        .get("kind")
        .and_then(Value::as_u64)
        .and_then(|kind| u32::try_from(kind).ok());
    let insert_text_format = raw
        .get("insertTextFormat")
        .and_then(Value::as_u64)
        .and_then(|format| u32::try_from(format).ok())
        .filter(|format| *format >= 1)
        .unwrap_or(1);
    let commit_characters = raw
        .get("commitCharacters")
        .and_then(Value::as_array)
        .map(|chars| {
            chars
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let preselected = raw
        .get("preselect")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let deprecated = raw
        .get("deprecated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tags = raw
        .get("tags")
        .and_then(Value::as_array)
        .map(|tags| {
            tags.iter()
                .filter_map(Value::as_u64)
                .filter_map(|tag| u32::try_from(tag).ok())
                .collect()
        })
        .unwrap_or_default();
    let data = raw.get("data").cloned();
    let text_edit = raw.get("textEdit").and_then(|te| {
        if let Some(edit) = deserialize_lsp::<lsp_types::CompletionTextEdit>(te) {
            return Some(completion_text_edit_from_lsp(edit));
        }
        let new_text = te.get("newText")?.as_str()?.to_string();
        if let Some(range_val) = te.get("range") {
            let range = deserialize_lsp::<LspRange>(range_val)?;
            return Some(CompletionTextEdit {
                insert_range: range,
                replace_range: None,
                new_text,
            });
        }
        let insert_range = deserialize_lsp::<LspRange>(te.get("insert")?)?;
        let replace_range = te
            .get("replace")
            .and_then(|v| deserialize_lsp::<LspRange>(v));
        Some(CompletionTextEdit {
            insert_range,
            replace_range,
            new_text,
        })
    });
    let additional_text_edits = raw
        .get("additionalTextEdits")
        .and_then(Value::as_array)
        .map(|edits| {
            edits
                .iter()
                .filter_map(|v| deserialize_lsp::<TextEdit>(v))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let command = raw.get("command").and_then(|cmd| {
        if let Some(name) = cmd.as_str() {
            if name.is_empty() {
                return None;
            }
            let arguments = raw
                .get("arguments")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Some(CompletionCommand {
                title: name.to_string(),
                command: name.to_string(),
                arguments,
            })
        } else {
            let name = cmd
                .get("command")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?
                .to_string();
            let title = cmd
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&name)
                .to_string();
            let arguments = cmd
                .get("arguments")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Some(CompletionCommand {
                title,
                command: name,
                arguments,
            })
        }
    });
    Some(CompletionItem {
        label,
        label_detail,
        label_description,
        detail,
        insert_text,
        filter_text,
        sort_text,
        kind,
        documentation,
        text_edit,
        additional_text_edits,
        command,
        insert_text_format,
        commit_characters,
        preselected,
        deprecated,
        tags,
        data,
        resolved: false,
        resolve_pending: false,
    })
}

pub fn parse_completion(result: &Value) -> Vec<CompletionItem> {
    parse_completion_list(result).0
}

/// Parse a single completion item (used for `completionItem/resolve`
/// responses) through the same normalization/bounding path as list items.
pub fn parse_completion_item(result: &Value) -> Option<CompletionItem> {
    let normalized = normalize_completion_item_value(result, None);
    deserialize_lsp::<lsp_types::CompletionItem>(&normalized)
        .map(completion_item_from_lsp)
        .or_else(|| parse_completion_item_fallback(&normalized))
        .map(bound_completion_item)
}

/// Reconstruct the payload sent to `completionItem/resolve` from a bounded
/// `CompletionItem`. Keeps `data` and the fields required by servers without
/// retaining a duplicate raw JSON copy per item.
pub fn completion_item_to_resolve_value(item: &CompletionItem) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("label".into(), json!(item.label));
    if !item.label_detail.is_empty() || !item.label_description.is_empty() {
        let mut details = serde_json::Map::new();
        if !item.label_detail.is_empty() {
            details.insert("detail".into(), json!(item.label_detail));
        }
        if !item.label_description.is_empty() {
            details.insert("description".into(), json!(item.label_description));
        }
        obj.insert("labelDetails".into(), Value::Object(details));
    }
    if let Some(kind) = item.kind {
        obj.insert("kind".into(), json!(kind));
    }
    if !item.detail.is_empty() {
        obj.insert("detail".into(), json!(item.detail));
    }
    if !item.documentation.is_empty() {
        obj.insert("documentation".into(), json!(item.documentation));
    }
    if item.deprecated {
        obj.insert("deprecated".into(), json!(true));
    }
    if item.preselected {
        obj.insert("preselect".into(), json!(true));
    }
    if !item.sort_text.is_empty() {
        obj.insert("sortText".into(), json!(item.sort_text));
    }
    obj.insert("filterText".into(), json!(item.filter_text));
    obj.insert("insertText".into(), json!(item.insert_text));
    obj.insert("insertTextFormat".into(), json!(item.insert_text_format));
    if let Some(edit) = &item.text_edit {
        if let Some(replace) = &edit.replace_range {
            obj.insert(
                "textEdit".into(),
                json!({
                    "newText": edit.new_text,
                    "insert": edit.insert_range,
                    "replace": replace,
                }),
            );
        } else {
            obj.insert(
                "textEdit".into(),
                json!({
                    "newText": edit.new_text,
                    "range": edit.insert_range,
                }),
            );
        }
    }
    if !item.additional_text_edits.is_empty() {
        if let Ok(edits) = serde_json::to_value(&item.additional_text_edits) {
            obj.insert("additionalTextEdits".into(), edits);
        }
    }
    if let Some(command) = &item.command {
        obj.insert(
            "command".into(),
            json!({
                "title": command.title,
                "command": command.command,
                "arguments": command.arguments,
            }),
        );
    }
    if !item.commit_characters.is_empty() {
        obj.insert("commitCharacters".into(), json!(item.commit_characters));
    }
    if !item.tags.is_empty() {
        obj.insert("tags".into(), json!(item.tags));
    }
    if let Some(data) = &item.data {
        obj.insert("data".into(), data.clone());
    }
    Value::Object(obj)
}

/// Parse a completion response, returning the items and whether the server
/// marked the list incomplete (the client should re-request as the user types).
pub fn parse_completion_list(result: &Value) -> (Vec<CompletionItem>, bool) {
    let (raw_items, incomplete, defaults): (
        Vec<&Value>,
        bool,
        Option<&serde_json::Map<String, Value>>,
    ) = match result {
        Value::Object(map) if map.get("items").is_some_and(Value::is_array) => {
            let defaults = map.get("itemDefaults").and_then(Value::as_object);
            if defaults.is_none() {
                if let Some(list) = deserialize_lsp::<lsp_types::CompletionList>(result) {
                    return (
                        list.items
                            .into_iter()
                            .take(MAX_COMPLETION_ITEMS)
                            .map(completion_item_from_lsp)
                            .map(bound_completion_item)
                            .collect(),
                        list.is_incomplete,
                    );
                }
            }
            (
                map.get("items")
                    .and_then(Value::as_array)
                    .map(|items| items.iter().take(MAX_COMPLETION_ITEMS).collect())
                    .unwrap_or_default(),
                map.get("isIncomplete")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                defaults,
            )
        }
        Value::Array(items) => {
            if let Some(parsed) = deserialize_lsp::<Vec<lsp_types::CompletionItem>>(result) {
                return (
                    parsed
                        .into_iter()
                        .take(MAX_COMPLETION_ITEMS)
                        .map(completion_item_from_lsp)
                        .map(bound_completion_item)
                        .collect(),
                    false,
                );
            }
            (items.iter().take(MAX_COMPLETION_ITEMS).collect(), false, None)
        }
        _ => return (Vec::new(), false),
    };
    let mut out = Vec::with_capacity(raw_items.len().min(MAX_COMPLETION_ITEMS));
    for raw in raw_items {
        let normalized = normalize_completion_item_value(raw, defaults);
        if let Some(item) = deserialize_lsp::<lsp_types::CompletionItem>(&normalized) {
            out.push(bound_completion_item(completion_item_from_lsp(item)));
        } else if let Some(item) = parse_completion_item_fallback(&normalized) {
            out.push(bound_completion_item(item));
        }
    }
    (out, incomplete)
}

fn marked_string_text(marked: lsp_types::MarkedString) -> String {
    match marked {
        lsp_types::MarkedString::String(text) => text,
        lsp_types::MarkedString::LanguageString(code) => code.value,
    }
}

pub fn parse_hover(result: &Value) -> Option<String> {
    if let Some(text) = result.as_str() {
        if text.trim().is_empty() {
            return None;
        }
        return Some(truncate_lsp_string(text.to_string(), MAX_HOVER_BYTES));
    }
    let hover = deserialize_lsp::<lsp_types::Hover>(result)?;
    let parts: Vec<String> = match hover.contents {
        lsp_types::HoverContents::Scalar(marked) => vec![marked_string_text(marked)],
        lsp_types::HoverContents::Array(items) => items
            .into_iter()
            .take(MAX_HOVER_PARTS)
            .map(marked_string_text)
            .collect(),
        lsp_types::HoverContents::Markup(content) => vec![content.value],
    };
    let limit = MAX_HOVER_BYTES.saturating_sub(LSP_TRUNCATION_MARKER.len());
    let mut text = String::new();
    let mut truncated = false;
    let mut parts = parts.into_iter().filter(|part| !part.is_empty());
    let mut count = 0usize;
    while let Some(part) = parts.next() {
        count += 1;
        if count > MAX_HOVER_PARTS {
            truncated = true;
            break;
        }
        if !text.is_empty() {
            let sep = "\n\n";
            if text.len() + sep.len() > limit {
                truncated = true;
                break;
            }
            text.push_str(sep);
        }
        let room = limit.saturating_sub(text.len());
        if part.len() <= room {
            text.push_str(&part);
        } else {
            let mut end = room;
            while end > 0 && !part.is_char_boundary(end) {
                end -= 1;
            }
            text.push_str(&part[..end]);
            truncated = true;
            break;
        }
    }
    if truncated {
        let mut keep = text.len().min(limit);
        while keep > 0 && !text.is_char_boundary(keep) {
            keep -= 1;
        }
        text.truncate(keep);
        text.push_str(LSP_TRUNCATION_MARKER);
    }
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Parse `textDocument/signatureHelp` responses or normalized signature help
/// returned by extension providers.
pub fn parse_signature_help(result: &Value) -> Option<SignatureHelpData> {
    let help = deserialize_lsp::<lsp_types::SignatureHelp>(result)?;
    let mut signatures = Vec::with_capacity(help.signatures.len());
    for signature in help.signatures {
        if signature.label.is_empty() {
            continue;
        }
        let documentation = signature
            .documentation
            .map(documentation_value_text)
            .unwrap_or_default();
        let parameters = signature
            .parameters
            .unwrap_or_default()
            .into_iter()
            .map(|param| {
                let (label_text, label_range) = match param.label {
                    lsp_types::ParameterLabel::Simple(text) => (text, None),
                    lsp_types::ParameterLabel::LabelOffsets([start, end]) => {
                        let sc = char_col_from_utf16(&signature.label, start);
                        let ec = char_col_from_utf16(&signature.label, end);
                        let text = signature
                            .label
                            .chars()
                            .skip(sc)
                            .take(ec.saturating_sub(sc))
                            .collect();
                        (text, Some((sc, ec)))
                    }
                };
                SignatureParameter {
                    label: label_text,
                    label_range,
                    documentation: param
                        .documentation
                        .map(documentation_value_text)
                        .unwrap_or_default(),
                }
            })
            .collect();
        signatures.push(SignatureInformation {
            label: signature.label,
            documentation,
            parameters,
            active_parameter: signature.active_parameter.map(|v| v as usize),
        });
    }
    if signatures.is_empty() {
        return None;
    }
    let active_signature = help
        .active_signature
        .map(|v| v as usize)
        .unwrap_or(0)
        .min(signatures.len() - 1);
    let active_parameter = help.active_parameter.map(|v| v as usize).unwrap_or(0);
    Some(SignatureHelpData {
        signatures,
        active_signature,
        active_parameter,
    })
}

fn location_from_lsp(value: &Value) -> Option<LspLocation> {
    if let Some(location) = deserialize_lsp::<lsp_types::Location>(value) {
        return Some(LspLocation {
            path: path_from_lsp_uri(&location.uri)?,
            range: location.range,
        });
    }
    if let Some(link) = deserialize_lsp::<lsp_types::LocationLink>(value) {
        return Some(LspLocation {
            path: path_from_lsp_uri(&link.target_uri)?,
            range: link.target_selection_range,
        });
    }
    None
}

pub fn parse_locations(result: &Value) -> Vec<LspLocation> {
    match result {
        Value::Array(items) => items.iter().filter_map(location_from_lsp).collect(),
        Value::Object(_) => location_from_lsp(result).into_iter().collect(),
        _ => Vec::new(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SymbolItem {
    pub name: String,
    pub detail: String,
    pub kind: u32,
    pub path: PathBuf,
    pub range: LspRange,
    /// Range to jump to / highlight (usually the identifier).
    pub selection: LspRange,
}

pub fn symbol_kind_label(kind: u32) -> &'static str {
    match kind {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        15 => "string",
        16 => "number",
        17 => "boolean",
        18 => "array",
        19 => "object",
        20 => "key",
        21 => "null",
        22 => "enum member",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "type parameter",
        _ => "symbol",
    }
}

#[allow(deprecated)]
fn push_document_symbol(
    symbol: lsp_types::DocumentSymbol,
    path: &PathBuf,
    container: Option<&str>,
    out: &mut Vec<SymbolItem>,
) {
    if out.len() >= MAX_SYMBOLS {
        return;
    }
    let name = truncate_lsp_string(symbol.name, MAX_SYMBOL_NAME_BYTES);
    let kind = enum_u32(&symbol.kind).unwrap_or(0);
    let detail = container
        .map(str::to_string)
        .unwrap_or_else(|| symbol_kind_label(kind).to_string());
    let detail = truncate_lsp_string(detail, MAX_SYMBOL_DETAIL_BYTES);
    out.push(SymbolItem {
        name: name.clone(),
        detail,
        kind,
        path: path.clone(),
        range: symbol.range,
        selection: symbol.selection_range,
    });
    if let Some(children) = symbol.children {
        for child in children {
            if out.len() >= MAX_SYMBOLS {
                break;
            }
            push_document_symbol(child, path, Some(&name), out);
        }
    }
}

fn push_symbol_information(info: lsp_types::SymbolInformation, out: &mut Vec<SymbolItem>) {
    if out.len() >= MAX_SYMBOLS {
        return;
    }
    let Some(path) = path_from_lsp_uri(&info.location.uri) else {
        return;
    };
    let kind = enum_u32(&info.kind).unwrap_or(0);
    let detail = info
        .container_name
        .unwrap_or_else(|| symbol_kind_label(kind).to_string());
    out.push(SymbolItem {
        name: truncate_lsp_string(info.name, MAX_SYMBOL_NAME_BYTES),
        detail: truncate_lsp_string(detail, MAX_SYMBOL_DETAIL_BYTES),
        kind,
        path,
        range: info.location.range,
        selection: info.location.range,
    });
}

fn push_workspace_symbol(symbol: lsp_types::WorkspaceSymbol, out: &mut Vec<SymbolItem>) {
    if out.len() >= MAX_SYMBOLS {
        return;
    }
    let lsp_types::OneOf::Left(location) = symbol.location else {
        return;
    };
    let Some(path) = path_from_lsp_uri(&location.uri) else {
        return;
    };
    let kind = enum_u32(&symbol.kind).unwrap_or(0);
    let detail = symbol
        .container_name
        .unwrap_or_else(|| symbol_kind_label(kind).to_string());
    out.push(SymbolItem {
        name: truncate_lsp_string(symbol.name, MAX_SYMBOL_NAME_BYTES),
        detail: truncate_lsp_string(detail, MAX_SYMBOL_DETAIL_BYTES),
        kind,
        path,
        range: location.range,
        selection: location.range,
    });
}

/// Parse `textDocument/documentSymbol` results: hierarchical `DocumentSymbol[]`
/// (which use `default_uri` for the file) or flat `SymbolInformation[]`.
pub fn parse_symbols(result: &Value, default_uri: Option<&str>) -> Vec<SymbolItem> {
    let mut out: Vec<SymbolItem> = Vec::new();
    let Some(items) = result.as_array() else {
        return out;
    };
    let default_path = default_uri.and_then(path_from_uri);
    if let Some(response) = deserialize_lsp::<lsp_types::DocumentSymbolResponse>(result) {
        match response {
            lsp_types::DocumentSymbolResponse::Flat(symbols) => {
                for info in symbols {
                    if out.len() >= MAX_SYMBOLS {
                        break;
                    }
                    push_symbol_information(info, &mut out);
                }
            }
            lsp_types::DocumentSymbolResponse::Nested(symbols) => {
                if let Some(path) = &default_path {
                    for symbol in symbols {
                        if out.len() >= MAX_SYMBOLS {
                            break;
                        }
                        push_document_symbol(symbol, path, None, &mut out);
                    }
                }
            }
        }
        return out;
    }
    for item in items {
        if out.len() >= MAX_SYMBOLS {
            break;
        }
        if let Some(symbol) = deserialize_lsp::<lsp_types::DocumentSymbol>(item) {
            if let Some(path) = &default_path {
                push_document_symbol(symbol, path, None, &mut out);
            }
            continue;
        }
        if let Some(info) = deserialize_lsp::<lsp_types::SymbolInformation>(item) {
            push_symbol_information(info, &mut out);
            continue;
        }
        if let Some(symbol) = deserialize_lsp::<lsp_types::WorkspaceSymbol>(item) {
            push_workspace_symbol(symbol, &mut out);
        }
    }
    out
}

pub fn parse_text_edits(result: &Value) -> Vec<TextEdit> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| deserialize_lsp::<TextEdit>(v))
        .collect()
}

// --------------------------------------------------------------------------
// Extended language feature results (document/workspace providers)

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentHighlight {
    pub range: LspRange,
    /// 1 = text, 2 = read, 3 = write (LSP numbering).
    pub kind: u32,
}

pub fn parse_document_highlights(result: &Value) -> Vec<DocumentHighlight> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let highlight = deserialize_lsp::<lsp_types::DocumentHighlight>(item)?;
            let kind = highlight
                .kind
                .as_ref()
                .and_then(enum_u32)
                .unwrap_or(1)
                .max(1);
            Some(DocumentHighlight {
                range: highlight.range,
                kind,
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentLink {
    pub range: LspRange,
    /// Raw target URI (file:// or external).
    pub target: Option<String>,
    /// Resolved filesystem path for `file://` targets.
    pub path: Option<PathBuf>,
    pub tooltip: String,
}

pub fn parse_document_links(result: &Value) -> Vec<DocumentLink> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let link = deserialize_lsp::<lsp_types::DocumentLink>(item)?;
            let target = link
                .target
                .as_ref()
                .map(|uri| uri.as_str().to_string())
                .filter(|target| !target.is_empty());
            let path = link.target.as_ref().and_then(path_from_lsp_uri);
            Some(DocumentLink {
                range: link.range,
                target,
                path,
                tooltip: link.tooltip.unwrap_or_default(),
            })
        })
        .collect()
}

/// Parse `textDocument/selectionRange` results into per-position chains,
/// innermost range first, outermost range last.
pub fn parse_selection_ranges(result: &Value) -> Vec<Vec<LspRange>> {
    fn collect(node: lsp_types::SelectionRange, chain: &mut Vec<LspRange>) {
        chain.push(node.range);
        if let Some(parent) = node.parent {
            collect(*parent, chain);
        }
    }
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| {
            let mut chain = Vec::new();
            if let Some(range) = deserialize_lsp::<lsp_types::SelectionRange>(item) {
                collect(range, &mut chain);
            }
            chain
        })
        .filter(|chain| !chain.is_empty())
        .collect()
}

/// One call/type hierarchy item. `raw` is the exact protocol item object so
/// follow-up requests forward server `data` (and any extra fields) unchanged.
#[derive(Clone, Debug, PartialEq)]
pub struct HierarchyItem {
    pub name: String,
    pub detail: String,
    pub kind: u32,
    pub uri: String,
    pub path: Option<PathBuf>,
    pub range: LspRange,
    pub selection: LspRange,
    pub raw: Value,
}

/// A related hierarchy item plus the call-site ranges relative to the item
/// that owns the relation (incoming caller sites or outgoing call targets).
#[derive(Clone, Debug, PartialEq)]
pub struct HierarchyRelation {
    pub item: HierarchyItem,
    pub ranges: Vec<LspRange>,
}

pub const MAX_HIERARCHY_ITEMS: usize = 256;
pub const MAX_HIERARCHY_RANGES: usize = 64;

fn hierarchy_item_from_parts(
    name: String,
    detail: Option<String>,
    kind: u32,
    uri: lsp_types::Uri,
    range: LspRange,
    selection: LspRange,
    raw: &Value,
) -> Option<HierarchyItem> {
    if name.is_empty() {
        return None;
    }
    let path = path_from_lsp_uri(&uri);
    Some(HierarchyItem {
        name: truncate_lsp_string(name, MAX_SYMBOL_NAME_BYTES),
        detail: truncate_lsp_string(detail.unwrap_or_default(), MAX_SYMBOL_DETAIL_BYTES),
        kind,
        uri: uri.to_string(),
        path,
        range,
        selection,
        raw: raw.clone(),
    })
}

fn parse_call_hierarchy_item(raw: &Value) -> Option<HierarchyItem> {
    let item = deserialize_lsp::<lsp_types::CallHierarchyItem>(raw)?;
    hierarchy_item_from_parts(
        item.name,
        item.detail,
        enum_u32(&item.kind).unwrap_or(0),
        item.uri,
        item.range,
        item.selection_range,
        raw,
    )
}

fn parse_type_hierarchy_item(raw: &Value) -> Option<HierarchyItem> {
    let item = deserialize_lsp::<lsp_types::TypeHierarchyItem>(raw)?;
    hierarchy_item_from_parts(
        item.name,
        item.detail,
        enum_u32(&item.kind).unwrap_or(0),
        item.uri,
        item.range,
        item.selection_range,
        raw,
    )
}

pub fn parse_call_hierarchy_items(result: &Value) -> Vec<HierarchyItem> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .take(MAX_HIERARCHY_ITEMS)
        .filter_map(parse_call_hierarchy_item)
        .collect()
}

pub fn parse_type_hierarchy_items(result: &Value) -> Vec<HierarchyItem> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .take(MAX_HIERARCHY_ITEMS)
        .filter_map(parse_type_hierarchy_item)
        .collect()
}

fn parse_call_hierarchy_relations(
    result: &Value,
    item_key: &str,
    ranges_for: impl Fn(&Value) -> Option<Vec<LspRange>>,
) -> Vec<HierarchyRelation> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .take(MAX_HIERARCHY_ITEMS)
        .filter_map(|raw| {
            let ranges = ranges_for(raw)?;
            let item = parse_call_hierarchy_item(raw.get(item_key)?)?;
            Some(HierarchyRelation {
                item,
                ranges: ranges
                    .into_iter()
                    .take(MAX_HIERARCHY_RANGES)
                    .collect(),
            })
        })
        .collect()
}

pub fn parse_call_hierarchy_incoming(result: &Value) -> Vec<HierarchyRelation> {
    parse_call_hierarchy_relations(result, "from", |raw| {
        deserialize_lsp::<lsp_types::CallHierarchyIncomingCall>(raw).map(|call| call.from_ranges)
    })
}

pub fn parse_call_hierarchy_outgoing(result: &Value) -> Vec<HierarchyRelation> {
    parse_call_hierarchy_relations(result, "to", |raw| {
        deserialize_lsp::<lsp_types::CallHierarchyOutgoingCall>(raw).map(|call| call.from_ranges)
    })
}

pub fn parse_type_hierarchy_supertypes(result: &Value) -> Vec<HierarchyRelation> {
    parse_type_hierarchy_items(result)
        .into_iter()
        .map(|item| HierarchyRelation {
            item,
            ranges: Vec::new(),
        })
        .collect()
}

pub fn parse_type_hierarchy_subtypes(result: &Value) -> Vec<HierarchyRelation> {
    parse_type_hierarchy_items(result)
        .into_iter()
        .map(|item| HierarchyRelation {
            item,
            ranges: Vec::new(),
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedEditingRanges {
    pub ranges: Vec<LspRange>,
    pub word_pattern: Option<String>,
}

pub const MAX_LINKED_EDITING_RANGES: usize = 64;

pub fn parse_linked_editing_ranges(result: &Value) -> Option<LinkedEditingRanges> {
    if !result.is_object() {
        return None;
    }
    let parsed = deserialize_lsp::<lsp_types::LinkedEditingRanges>(result)?;
    let ranges = parsed
        .ranges
        .into_iter()
        .filter(|range| range.start <= range.end)
        .take(MAX_LINKED_EDITING_RANGES)
        .collect::<Vec<_>>();
    if ranges.is_empty() {
        return None;
    }
    let word_pattern = parsed.word_pattern.filter(|pattern| !pattern.is_empty());
    Some(LinkedEditingRanges {
        ranges,
        word_pattern,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ColorValue {
    pub red: f32,
    pub green: f32,
    pub blue: f32,
    pub alpha: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColorInformation {
    pub range: LspRange,
    pub color: ColorValue,
}

pub fn parse_color_informations(result: &Value) -> Vec<ColorInformation> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            if let Some(info) = deserialize_lsp::<lsp_types::ColorInformation>(item) {
                return Some(ColorInformation {
                    range: info.range,
                    color: ColorValue {
                        red: info.color.red,
                        green: info.color.green,
                        blue: info.color.blue,
                        alpha: info.color.alpha,
                    },
                });
            }
            let range = deserialize_lsp::<LspRange>(item.get("range")?)?;
            let color = item.get("color")?.as_object()?;
            let channel = |key: &str, default: f32| {
                color
                    .get(key)
                    .and_then(Value::as_f64)
                    .map(|v| v as f32)
                    .unwrap_or(default)
            };
            Some(ColorInformation {
                range,
                color: ColorValue {
                    red: channel("red", 0.0),
                    green: channel("green", 0.0),
                    blue: channel("blue", 0.0),
                    alpha: channel("alpha", 1.0),
                },
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColorPresentation {
    pub label: String,
    pub text_edit: Option<TextEdit>,
    pub additional_text_edits: Vec<TextEdit>,
}

pub fn parse_color_presentations(result: &Value) -> Vec<ColorPresentation> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            if let Some(presentation) = deserialize_lsp::<lsp_types::ColorPresentation>(item) {
                let text_edit = presentation.text_edit;
                let additional_text_edits =
                    presentation.additional_text_edits.unwrap_or_default();
                if presentation.label.is_empty()
                    && text_edit.is_none()
                    && additional_text_edits.is_empty()
                {
                    return None;
                }
                return Some(ColorPresentation {
                    label: presentation.label,
                    text_edit,
                    additional_text_edits,
                });
            }
            if !item.is_object() {
                return None;
            }
            let label = item
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let text_edit = item
                .get("textEdit")
                .and_then(|v| deserialize_lsp::<TextEdit>(v));
            let additional_text_edits = item
                .get("additionalTextEdits")
                .and_then(|v| v.as_array())
                .map(|edits| {
                    edits
                        .iter()
                        .filter_map(|v| deserialize_lsp::<TextEdit>(v))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if label.is_empty() && text_edit.is_none() && additional_text_edits.is_empty() {
                return None;
            }
            Some(ColorPresentation {
                label,
                text_edit,
                additional_text_edits,
            })
        })
        .collect()
}

/// Parse standard LSP or extension-provided folding ranges (`{start, end}` and
/// `{startLine, endLine}` 0-based lines) into sorted, de-duplicated inclusive
/// line ranges clipped to the document.
pub fn parse_folding_ranges(result: &Value, line_count: usize) -> Vec<(usize, usize)> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    if line_count == 0 {
        return Vec::new();
    }
    let last_line = line_count - 1;
    let mut raw_ranges: Vec<(i64, i64)> = Vec::new();
    if let Some(parsed) = deserialize_lsp::<Vec<lsp_types::FoldingRange>>(result) {
        raw_ranges.extend(
            parsed
                .into_iter()
                .map(|range| (i64::from(range.start_line), i64::from(range.end_line))),
        );
    } else {
        for item in items {
            if let Some(range) = deserialize_lsp::<lsp_types::FoldingRange>(item) {
                raw_ranges.push((i64::from(range.start_line), i64::from(range.end_line)));
                continue;
            }
            let start = item
                .get("start")
                .and_then(Value::as_i64)
                .or_else(|| item.get("startLine").and_then(Value::as_i64));
            let end = item
                .get("end")
                .and_then(Value::as_i64)
                .or_else(|| item.get("endLine").and_then(Value::as_i64));
            if let (Some(start), Some(end)) = (start, end) {
                raw_ranges.push((start, end));
            }
        }
    }
    let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(raw_ranges.len());
    for (start, end) in raw_ranges {
        if start < 0 || end <= start {
            continue;
        }
        let start = start as usize;
        if start > last_line {
            continue;
        }
        let end = (end as usize).min(last_line);
        if end <= start {
            continue;
        }
        ranges.push((start, end));
    }
    ranges.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if last.0 == start {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

// ==========================================================================
// Client

const INIT_ID: i32 = 1;
const MAX_PENDING_MESSAGES: usize = 1024;
const MAX_TAGS: usize = 4096;
/// Upper bound on `workspace/configuration` items answered from server input.
/// bucode supports a single workspace folder, so more items are malformed or
/// hostile and must not amplify into an unbounded response vector.
const MAX_CONFIGURATION_ITEMS: usize = 64;
/// Upper bounds for untrusted language-server transports. `lsp-server`'s
/// reader allocates whatever `Content-Length` advertises and reads headers
/// without a line cap, so we frame messages through these bounded helpers.
const MAX_LSP_HEADER_LINE: usize = 8 * 1024;
const MAX_LSP_HEADER_BYTES: usize = 64 * 1024;
const MAX_LSP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_LOG_LINE: usize = 4096;
const MAX_STDERR_LOG_LINES: usize = 4000;
const MAX_STDERR_LOG_BYTES: usize = 512 * 1024;

struct BoundedLine {
    total: usize,
    truncated: bool,
    terminated: bool,
}

/// Read one `\n`-terminated line, storing at most `max_store` bytes in
/// `buf` while draining the rest so an untrusted writer cannot stall on a
/// full pipe or allocate an unbounded line.
fn read_line_bounded(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max_store: usize,
) -> std::io::Result<Option<BoundedLine>> {
    buf.clear();
    let mut total = 0usize;
    let mut truncated = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if total == 0 {
                return Ok(None);
            }
            return Ok(Some(BoundedLine {
                total,
                truncated,
                terminated: false,
            }));
        }
        let (chunk, ended, consume) = match memchr::memchr(b'\n', available) {
            Some(pos) => (&available[..=pos], true, pos + 1),
            None => (available, false, available.len()),
        };
        if buf.len() < max_store {
            let room = max_store - buf.len();
            let take = chunk.len().min(room);
            buf.extend_from_slice(&chunk[..take]);
            if take < chunk.len() {
                truncated = true;
            }
        } else {
            truncated = true;
        }
        total += consume;
        reader.consume(consume);
        if ended {
            return Ok(Some(BoundedLine {
                total,
                truncated,
                terminated: true,
            }));
        }
    }
}

/// Read one `Content-Length` framed LSP message with bounded header and
/// payload sizes, then deserialize through `lsp_server::Message`'s serde
/// representation.
fn read_message_bounded(reader: &mut impl BufRead) -> std::io::Result<Option<Message>> {
    let mut header = Vec::new();
    let mut header_bytes = 0usize;
    let mut content_length = None;
    loop {
        let Some(line) = read_line_bounded(reader, &mut header, MAX_LSP_HEADER_LINE)? else {
            if header_bytes == 0 {
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated LSP header",
            ));
        };
        if line.truncated || line.total > MAX_LSP_HEADER_LINE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "LSP header line exceeds limit",
            ));
        }
        if !line.terminated || !header.ends_with(b"\r\n") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed LSP header line",
            ));
        }
        header_bytes = header_bytes.saturating_add(line.total);
        if header_bytes > MAX_LSP_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "LSP headers exceed limit",
            ));
        }
        let content = &header[..header.len() - 2];
        if content.is_empty() {
            break;
        }
        let Some((name, value)) = std::str::from_utf8(content)
            .ok()
            .and_then(|text| text.split_once(": "))
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed LSP header",
            ));
        };
        if name.eq_ignore_ascii_case("Content-Length") {
            let size = value.parse::<usize>().map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid Content-Length")
            })?;
            if size > MAX_LSP_MESSAGE_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("LSP message length {size} exceeds limit"),
                ));
            }
            content_length = Some(size);
        }
    }
    let Some(size) = content_length else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing Content-Length",
        ));
    };
    let mut payload = vec![0u8; size];
    reader.read_exact(&mut payload)?;
    let msg = serde_json::from_slice::<Message>(&payload).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("malformed LSP payload: {error}"),
        )
    })?;
    Ok(Some(msg))
}

struct Shared {
    tx: Mutex<Option<Sender<Message>>>,
    initialized: AtomicBool,
    pending: Mutex<Vec<Message>>,
    next_id: AtomicI64,
    tags: Mutex<HashMap<RequestId, LspRequestTag>>,
    child: Mutex<Option<Child>>,
    closed: AtomicBool,
    capabilities: Mutex<ServerCapabilities>,
    workspace_folders: Option<Vec<lsp_types::WorkspaceFolder>>,
}

impl Shared {
    fn send_raw(&self, msg: Message) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        let guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().is_some_and(|tx| tx.send(msg).is_ok())
    }

    /// Returns false when the transport is closed and the message was neither
    /// sent nor queued.
    fn send_or_queue(&self, msg: Message) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if self.initialized.load(Ordering::SeqCst) {
            drop(pending);
            return self.send_raw(msg);
        }
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        while pending.len() >= MAX_PENDING_MESSAGES {
            let evicted = pending.remove(0);
            if let Message::Request(req) = evicted {
                self.tags
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&req.id);
            }
        }
        pending.push(msg);
        true
    }

    fn flush_after_initialized(&self) {
        // Hold the pending lock across the transition so a concurrent
        // send_or_queue() cannot observe `initialized == false`, then append
        // after the queue was drained.
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        self.initialized.store(true, Ordering::SeqCst);
        self.send_raw(Message::Notification(Notification::new(
            "initialized".into(),
            lsp_types::InitializedParams {},
        )));
        for msg in pending.drain(..) {
            self.send_raw(msg);
        }
        drop(pending);
    }

    fn clear_pending_and_tags(&self) {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.tags.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    fn stop(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // Dropping the sender wakes the writer thread so it closes stdin.
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(tx);
        self.clear_pending_and_tags();
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(child) = child.as_mut() {
            // Signal termination immediately (a quick syscall), but reap on a
            // short-lived worker so shutdown never blocks the UI thread while
            // waiting for the child to exit.
            let _ = child.kill();
        }
        if let Some(mut child) = child {
            let waited = thread::Builder::new()
                .name("bucode-lsp-reap".into())
                .spawn(move || {
                    let _ = child.wait();
                });
            if let Err(error) = waited {
                // Thread creation failed: keep shutting down without blocking
                // the caller; the OS reaps the already-killed child at exit.
                let _ = error;
            }
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A running language server handle (cheap to clone).
#[derive(Clone)]
pub struct LspClient {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for LspClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspClient")
            .field("initialized", &self.is_initialized())
            .finish()
    }
}

impl LspClient {
    /// Spawn the server and start the initialize handshake. Events are
    /// delivered on the reader thread.
    pub fn start(spec: &ServerSpec, on_event: LspCallback) -> Result<LspClient, String> {
        if spec.command.is_empty() {
            return Err("empty server command".into());
        }
        let mut cmd = Command::new(&spec.command[0]);
        cmd.args(&spec.command[1..]);
        if let Some(root) = &spec.root {
            if root.is_dir() {
                cmd.current_dir(root);
            }
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", spec.command[0]))?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("no stdin pipe for language server".into());
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("no stdout pipe for language server".into());
        };
        let stderr = child.stderr.take();
        let (tx, rx) = std::sync::mpsc::channel::<Message>();
        let params = initialize_params(spec);
        let workspace_folders = params.workspace_folders.clone();
        let shared = Arc::new(Shared {
            tx: Mutex::new(Some(tx)),
            initialized: AtomicBool::new(false),
            pending: Mutex::new(Vec::new()),
            next_id: AtomicI64::new(2),
            tags: Mutex::new(HashMap::new()),
            child: Mutex::new(Some(child)),
            closed: AtomicBool::new(false),
            capabilities: Mutex::new(ServerCapabilities::default()),
            workspace_folders,
        });

        // Writer thread: the only owner of stdin. It holds only a weak
        // reference to `Shared`, so dropping the last client closes the
        // channel and ends the thread.
        {
            let mut stdin = BufWriter::new(stdin);
            let weak = Arc::downgrade(&shared);
            let callback = on_event.clone();
            if let Err(error) = thread::Builder::new()
                .name("bucode-lsp-writer".into())
                .spawn(move || {
                    while let Ok(msg) = rx.recv() {
                        if let Err(error) = msg.write(&mut stdin) {
                            if let Some(shared) = weak.upgrade() {
                                if !shared.closed.swap(true, Ordering::SeqCst) {
                                    callback(LspEvent::Failed {
                                        error: format!("language server write failed: {error}"),
                                    });
                                    shared.stop();
                                }
                            }
                            break;
                        }
                    }
                    let _ = stdin.flush();
                })
            {
                shared.stop();
                return Err(format!("cannot start LSP writer thread: {error}"));
            }
        }

        // Stderr thread: forward server logs.
        if let Some(stderr) = stderr {
            let callback = on_event.clone();
            let label = spec.language_id.clone();
            if let Err(error) = thread::Builder::new()
                .name("bucode-lsp-stderr".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    let mut line = Vec::new();
                    let mut forwarded_lines = 0usize;
                    let mut forwarded_bytes = 0usize;
                    // Keep draining to EOF even after the forwarding caps are
                    // hit; stopping early would leave a full pipe and block the
                    // language server.
                    while let Ok(Some(read)) =
                        read_line_bounded(&mut reader, &mut line, MAX_STDERR_LOG_LINE)
                    {
                        if forwarded_lines >= MAX_STDERR_LOG_LINES
                            || forwarded_bytes >= MAX_STDERR_LOG_BYTES
                        {
                            continue;
                        }
                        let mut end = line.len();
                        if read.terminated && end > 0 && line[end - 1] == b'\n' {
                            end -= 1;
                            if end > 0 && line[end - 1] == b'\r' {
                                end -= 1;
                            }
                        }
                        let text = String::from_utf8_lossy(&line[..end]);
                        let text = text.trim();
                        if text.is_empty() {
                            continue;
                        }
                        forwarded_lines += 1;
                        forwarded_bytes = forwarded_bytes.saturating_add(text.len());
                        let suffix = if read.truncated { "…" } else { "" };
                        callback(LspEvent::Log {
                            level: 3,
                            message: format!("[{label}] {text}{suffix}"),
                        });
                    }
                })
            {
                shared.stop();
                return Err(format!("cannot start LSP stderr thread: {error}"));
            }
        }

        // Reader thread: parse frames, dispatch events, answer server requests.
        // It only holds a Weak reference so the last client drop can run
        // `Shared::drop` (which kills the child and unblocks stdout).
        {
            let weak = Arc::downgrade(&shared);
            let callback = on_event.clone();
            if let Err(error) = thread::Builder::new()
                .name("bucode-lsp-reader".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    loop {
                        match read_message_bounded(&mut reader) {
                            Ok(Some(msg)) => {
                                let Some(shared) = weak.upgrade() else {
                                    return;
                                };
                                handle_incoming(&shared, &msg, &callback);
                            }
                            Ok(None) => break,
                            Err(error) => {
                                if weak
                                    .upgrade()
                                    .is_some_and(|shared| !shared.closed.load(Ordering::SeqCst))
                                {
                                    callback(LspEvent::Log {
                                        level: 1,
                                        message: format!("LSP protocol error: {error}"),
                                    });
                                }
                                break;
                            }
                        }
                    }
                    let Some(shared) = weak.upgrade() else {
                        return;
                    };
                    let was_closed = shared.closed.swap(true, Ordering::SeqCst);
                    shared
                        .tx
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    shared.clear_pending_and_tags();
                    let code = {
                        let mut guard = shared
                            .child
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        match guard.as_mut() {
                            Some(child) => match child.try_wait() {
                                Ok(Some(status)) => {
                                    let code = status.code();
                                    guard.take();
                                    code
                                }
                                _ => {
                                    let _ = child.kill();
                                    let status = child.wait().ok();
                                    guard.take();
                                    status.and_then(|s| s.code())
                                }
                            },
                            None => None,
                        }
                    };
                    if !was_closed {
                        callback(LspEvent::Exited { code });
                    }
                })
            {
                shared.stop();
                return Err(format!("cannot start LSP reader thread: {error}"));
            }
        }

        let client = LspClient { shared };
        // Emit Started synchronously before initialize can possibly produce a
        // response/Initialized/Failed event, so listeners register the client
        // first.
        on_event(LspEvent::Started {
            client: client.clone(),
        });
        let init_msg = Message::Request(Request::new(
            RequestId::from(INIT_ID),
            "initialize".into(),
            params,
        ));
        if !client.shared.send_raw(init_msg) {
            client.shared.stop();
            return Err("language server stdin closed during initialize".into());
        }
        Ok(client)
    }

    pub fn is_initialized(&self) -> bool {
        self.shared.initialized.load(Ordering::SeqCst)
    }

    pub fn capabilities(&self) -> ServerCapabilities {
        self.shared
            .capabilities
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Borrow the completion capability without cloning the full
    /// `ServerCapabilities` (used on per-keystroke and per-frame paths).
    pub fn with_completion_capability<R>(&self, f: impl FnOnce(&ProviderCapability) -> R) -> R {
        let guard = self
            .shared
            .capabilities
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        f(&guard.completion)
    }

    /// Send a request; `tag` is returned with the matching `Response` event.
    pub fn request(&self, method: &str, params: impl Serialize, tag: LspRequestTag) -> i64 {
        let id = self.shared.next_id.fetch_add(1, Ordering::SeqCst);
        if self.shared.closed.load(Ordering::SeqCst) {
            return id;
        }
        let req_id = RequestId::from(i32::try_from(id).unwrap_or(i32::MAX));
        {
            let mut tags = self
                .shared
                .tags
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if tags.len() >= MAX_TAGS {
                if let Some(oldest) = tags.keys().min().cloned() {
                    tags.remove(&oldest);
                }
            }
            tags.insert(req_id.clone(), tag);
        }
        let params = serde_json::to_value(params).unwrap_or(Value::Null);
        let sent = self
            .shared
            .send_or_queue(Message::Request(Request::new(
                req_id.clone(),
                method.to_string(),
                params,
            )));
        if !sent {
            self.shared
                .tags
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&req_id);
        }
        id
    }

    /// Answer a server-initiated request.
    pub fn respond(&self, id: RequestId, result: impl Serialize) {
        let result = serde_json::to_value(result).unwrap_or(Value::Null);
        self.shared
            .send_raw(Message::Response(Response::new_ok(id, result)));
    }

    pub fn notify(&self, method: &str, params: impl Serialize) {
        let params = serde_json::to_value(params).unwrap_or(Value::Null);
        self.shared
            .send_or_queue(Message::Notification(Notification::new(
                method.to_string(),
                params,
            )));
    }

    /// Kill the server and stop its threads.
    pub fn shutdown(&self) {
        self.shared.stop();
    }
}

#[allow(deprecated)]
fn initialize_params(spec: &ServerSpec) -> lsp_types::InitializeParams {
    let root = spec.root.as_ref().filter(|r| r.is_dir()).cloned();
    let root_uri = root.as_ref().map(|r| uri_from_path(r));
    let root_path = root.as_ref().map(|r| r.to_string_lossy().into_owned());
    let workspace_folders = root.as_ref().map(|r| {
        vec![lsp_types::WorkspaceFolder {
            uri: uri_from_path(r),
            name: r
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "workspace".into()),
        }]
    });
    let capabilities = lsp_types::ClientCapabilities {
        workspace: Some(lsp_types::WorkspaceClientCapabilities {
            configuration: Some(true),
            workspace_folders: Some(true),
            apply_edit: Some(true),
            workspace_edit: Some(lsp_types::WorkspaceEditClientCapabilities {
                document_changes: Some(true),
                resource_operations: Some(vec![
                    lsp_types::ResourceOperationKind::Create,
                    lsp_types::ResourceOperationKind::Rename,
                    lsp_types::ResourceOperationKind::Delete,
                ]),
                failure_handling: Some(lsp_types::FailureHandlingKind::Abort),
                normalizes_line_endings: Some(false),
                ..Default::default()
            }),
            did_change_configuration: Some(
                lsp_types::DidChangeConfigurationClientCapabilities {
                    dynamic_registration: Some(false),
                },
            ),
            file_operations: Some(lsp_types::WorkspaceFileOperationsClientCapabilities {
                dynamic_registration: Some(false),
                did_create: Some(true),
                will_create: Some(false),
                did_rename: Some(true),
                will_rename: Some(false),
                did_delete: Some(true),
                will_delete: Some(false),
            }),
            ..Default::default()
        }),
        text_document: Some(lsp_types::TextDocumentClientCapabilities {
            synchronization: Some(lsp_types::TextDocumentSyncClientCapabilities {
                dynamic_registration: Some(false),
                will_save: Some(false),
                will_save_wait_until: Some(false),
                did_save: Some(true),
            }),
            completion: Some(lsp_types::CompletionClientCapabilities {
                dynamic_registration: Some(false),
                context_support: Some(true),
                completion_item: Some(lsp_types::CompletionItemCapability {
                    snippet_support: Some(true),
                    documentation_format: Some(vec![
                        lsp_types::MarkupKind::Markdown,
                        lsp_types::MarkupKind::PlainText,
                    ]),
                    commit_characters_support: Some(true),
                    deprecated_support: Some(true),
                    preselect_support: Some(true),
                    tag_support: Some(lsp_types::TagSupport {
                        value_set: vec![lsp_types::CompletionItemTag::DEPRECATED],
                    }),
                    insert_replace_support: Some(true),
                    resolve_support: Some(
                        lsp_types::CompletionItemCapabilityResolveSupport {
                            properties: vec![
                                "documentation".into(),
                                "detail".into(),
                                "additionalTextEdits".into(),
                                "command".into(),
                                "labelDetails".into(),
                            ],
                        },
                    ),
                    label_details_support: Some(true),
                    ..Default::default()
                }),
                completion_list: Some(lsp_types::CompletionListCapability {
                    item_defaults: Some(vec![
                        "commitCharacters".into(),
                        "editRange".into(),
                        "insertTextFormat".into(),
                        "data".into(),
                    ]),
                }),
                ..Default::default()
            }),
            hover: Some(lsp_types::HoverClientCapabilities {
                dynamic_registration: Some(false),
                content_format: Some(vec![
                    lsp_types::MarkupKind::Markdown,
                    lsp_types::MarkupKind::PlainText,
                ]),
            }),
            definition: Some(lsp_types::GotoCapability {
                dynamic_registration: Some(false),
                link_support: Some(false),
            }),
            formatting: Some(lsp_types::DocumentFormattingClientCapabilities {
                dynamic_registration: Some(false),
            }),
            document_symbol: Some(lsp_types::DocumentSymbolClientCapabilities {
                dynamic_registration: Some(false),
                hierarchical_document_symbol_support: Some(true),
                ..Default::default()
            }),
            rename: Some(lsp_types::RenameClientCapabilities {
                dynamic_registration: Some(false),
                prepare_support: Some(false),
                ..Default::default()
            }),
            references: Some(lsp_types::ReferenceClientCapabilities {
                dynamic_registration: Some(false),
            }),
            code_action: Some(lsp_types::CodeActionClientCapabilities {
                dynamic_registration: Some(false),
                is_preferred_support: Some(true),
                code_action_literal_support: Some(lsp_types::CodeActionLiteralSupport {
                    code_action_kind: lsp_types::CodeActionKindLiteralSupport {
                        value_set: [
                            "quickfix",
                            "refactor",
                            "refactor.extract",
                            "refactor.inline",
                            "refactor.rewrite",
                            "source",
                        ]
                        .into_iter()
                        .map(str::to_string)
                        .collect(),
                    },
                }),
                ..Default::default()
            }),
            publish_diagnostics: Some(lsp_types::PublishDiagnosticsClientCapabilities {
                related_information: Some(false),
                version_support: Some(false),
                ..Default::default()
            }),
            linked_editing_range: Some(lsp_types::LinkedEditingRangeClientCapabilities {
                dynamic_registration: Some(false),
            }),
            call_hierarchy: Some(lsp_types::CallHierarchyClientCapabilities {
                dynamic_registration: Some(false),
            }),
            type_hierarchy: Some(lsp_types::TypeHierarchyClientCapabilities {
                dynamic_registration: Some(false),
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    lsp_types::InitializeParams {
        process_id: Some(std::process::id()),
        client_info: Some(lsp_types::ClientInfo {
            name: "bucode".into(),
            version: Some(env!("CARGO_PKG_VERSION").into()),
        }),
        root_path,
        root_uri,
        workspace_folders,
        capabilities,
        ..Default::default()
    }
}

fn handle_incoming(shared: &Arc<Shared>, msg: &Message, callback: &LspCallback) {
    match msg {
        Message::Request(req) => {
            if req.method == "workspace/applyEdit" {
                let Some(edit_value) = req.params.get("edit") else {
                    let response = lsp_types::ApplyWorkspaceEditResponse {
                        applied: false,
                        failure_reason: Some("missing edit".into()),
                        failed_change: None,
                    };
                    shared.send_raw(Message::Response(Response::new_ok(
                        req.id.clone(),
                        serde_json::to_value(response).unwrap_or_else(|_| json!({ "applied": false })),
                    )));
                    return;
                };
                let edit = parse_workspace_edit(edit_value);
                callback(LspEvent::ApplyWorkspaceEdit {
                    id: req.id.clone(),
                    edit,
                });
                return;
            }
            // Server -> client request: answer with the least surprising default.
            let refresh = match req.method.as_str() {
                "workspace/semanticTokens/refresh" => Some(LspRefreshKind::SemanticTokens),
                "workspace/inlayHint/refresh" => Some(LspRefreshKind::InlayHints),
                "workspace/codeLens/refresh" => Some(LspRefreshKind::CodeLenses),
                "workspace/foldingRange/refresh" => Some(LspRefreshKind::FoldingRanges),
                _ => None,
            };
            if let Some(kind) = refresh {
                callback(LspEvent::Refresh { kind });
            }
            let result = match req.method.as_str() {
                "workspace/configuration" => {
                    let n = serde_json::from_value::<lsp_types::ConfigurationParams>(
                        req.params.clone(),
                    )
                    .map(|params| params.items.len())
                    .unwrap_or_else(|_| {
                        req.params
                            .pointer("/items")
                            .and_then(Value::as_array)
                            .map(Vec::len)
                            .unwrap_or(0)
                    })
                    .min(MAX_CONFIGURATION_ITEMS);
                    Value::Array(vec![Value::Null; n])
                }
                "workspace/workspaceFolders" => shared
                    .workspace_folders
                    .as_ref()
                    .and_then(|folders| serde_json::to_value(folders).ok())
                    .unwrap_or(Value::Null),
                _ => Value::Null,
            };
            shared.send_raw(Message::Response(Response::new_ok(
                req.id.clone(),
                result,
            )));
        }
        Message::Notification(not) => match not.method.as_str() {
            "textDocument/publishDiagnostics" => {
                if let Some((path, diagnostics)) = parse_diagnostics(&not.params) {
                    callback(LspEvent::Diagnostics { path, diagnostics });
                }
            }
            "window/logMessage" | "window/showMessage" => {
                let parsed = if not.method == "window/showMessage" {
                    deserialize_lsp::<lsp_types::ShowMessageParams>(&not.params)
                        .map(|params| (params.typ, params.message))
                } else {
                    deserialize_lsp::<lsp_types::LogMessageParams>(&not.params)
                        .map(|params| (params.typ, params.message))
                };
                let (level, message) = match parsed {
                    Some((typ, message)) => {
                        let level = serde_json::to_value(&typ)
                            .ok()
                            .and_then(|value| value.as_i64())
                            .unwrap_or(3);
                        (level, message)
                    }
                    None => (
                        not.params
                            .pointer("/type")
                            .and_then(Value::as_i64)
                            .unwrap_or(3),
                        not.params
                            .pointer("/message")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    ),
                };
                if !message.is_empty() {
                    callback(LspEvent::Log { level, message });
                }
            }
            _ => {}
        },
        Message::Response(resp) => {
            if resp.id == RequestId::from(INIT_ID) {
                match &resp.response_result {
                    Err(error) => {
                        let text = format!("initialize failed: {}", error.message);
                        shared.clear_pending_and_tags();
                        callback(LspEvent::Failed { error: text });
                        shared.stop();
                    }
                    Ok(result) => {
                        let capabilities = match deserialize_lsp::<lsp_types::InitializeResult>(
                            result,
                        ) {
                            Some(init) => ServerCapabilities::from_lsp(
                                &init.capabilities,
                                result.pointer("/capabilities"),
                            ),
                            None => ServerCapabilities::parse(
                                result.pointer("/capabilities"),
                            ),
                        };
                        *shared
                            .capabilities
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = capabilities;
                        shared.flush_after_initialized();
                        callback(LspEvent::Initialized);
                    }
                }
                return;
            }
            let tag = shared
                .tags
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&resp.id);
            if let Some(tag) = tag {
                let result = match &resp.response_result {
                    Ok(value) => Ok(value.clone()),
                    Err(error) => Err(error.message.clone()),
                };
                callback(LspEvent::Response { tag, result });
            }
        }
    }
}

/// Is `program` runnable? A path with a separator must exist; a bare name is
/// searched in `$PATH`.
pub fn command_available(program: &str) -> bool {
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn uri_round_trip_with_spaces_and_unicode() {
        let path = std::env::temp_dir().join("bucode uri test é/file name.rs");
        let uri = uri_from_path(&path);
        let uri_text = uri.as_str();
        assert!(uri_text.starts_with("file:///"), "{uri_text}");
        assert!(!uri_text.contains(' '), "{uri_text}");
        let back = path_from_uri(uri_text).unwrap();
        // The file does not exist so canonicalize leaves the path as-is; the
        // temp dir may be a symlink on some systems, compare file name + tail.
        assert!(back.ends_with("file name.rs"), "{back:?}");
        assert!(uri_text.contains("%20"), "{uri_text}");
        assert!(uri_text.contains("%C3%A9"), "{uri_text}");
        assert_eq!(path_from_lsp_uri(&uri).unwrap(), back);
    }

    #[test]
    fn typed_uri_rejects_non_file_schemes_and_remote_authorities() {
        assert_eq!(
            path_from_uri("file:///tmp/dir/file%20name.rs"),
            Some(PathBuf::from("/tmp/dir/file name.rs"))
        );
        assert_eq!(
            path_from_uri("file://localhost/tmp/a.rs"),
            Some(PathBuf::from("/tmp/a.rs"))
        );
        assert_eq!(path_from_uri("https://example.com/tmp/a.rs"), None);
        assert_eq!(path_from_uri("untitled:Untitled-1"), None);
        assert_eq!(path_from_uri("file://remotehost/tmp/a.rs"), None);
        assert_eq!(path_from_uri("not a uri"), None);

        let parsed: lsp_types::Uri = "file:///tmp/%C3%A9.rs".parse().unwrap();
        assert_eq!(path_from_lsp_uri(&parsed), Some(PathBuf::from("/tmp/é.rs")));
        let remote: lsp_types::Uri = "file://server/share/x.rs".parse().unwrap();
        assert_eq!(path_from_lsp_uri(&remote), None);
    }

    #[test]
    fn parses_workspace_file_operation_capabilities() {
        let caps = ServerCapabilities::parse(Some(&json!({
            "workspace": {
                "fileOperations": {
                    "didCreate": { "filters": [{ "scheme": "file" }] },
                    "didRename": [{ "scheme": "file" }],
                    "didDelete": false,
                    "willRename": [{ "scheme": "file" }],
                    "willCreate": [],
                }
            }
        })));
        assert!(caps.file_operations.did_create);
        assert!(caps.file_operations.did_rename);
        assert!(!caps.file_operations.did_delete);
        assert!(caps.file_operations.will_rename);
        assert!(!caps.file_operations.will_create);
        assert!(!caps.file_operations.will_delete);
    }

    #[test]
    fn frames_round_trip() {
        let mut buf: Vec<u8> = Vec::new();
        let msg = Message::Request(Request::new(
            RequestId::from(1),
            "initialize".into(),
            json!({"x": "é"}),
        ));
        msg.write(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("Content-Length: "));
        assert!(text.contains("\r\n\r\n"));
        assert!(text.contains("\"jsonrpc\":\"2.0\""));
        let mut cursor = Cursor::new(buf);
        let back = Message::read(&mut cursor).unwrap().unwrap();
        match back {
            Message::Request(req) => {
                assert_eq!(req.id, RequestId::from(1));
                assert_eq!(req.method, "initialize");
                assert_eq!(req.params, json!({"x": "é"}));
            }
            other => panic!("unexpected message: {other:?}"),
        }
        assert!(Message::read(&mut cursor).unwrap().is_none());
    }

    #[test]
    fn frames_request_notification_and_response_variants() {
        let mut buf = Vec::new();
        let messages = [
            Message::Request(Request::new(
                RequestId::from("req-7".to_string()),
                "textDocument/hover".into(),
                json!({"line": 1}),
            )),
            Message::Notification(Notification::new(
                "textDocument/didOpen".into(),
                json!({"text": "héllo"}),
            )),
            Message::Response(Response::new_ok(
                RequestId::from(9),
                json!({"contents": "ok"}),
            )),
            Message::Response(Response::new_err(
                RequestId::from(10),
                -32602,
                "invalid params".to_string(),
            )),
        ];
        for msg in &messages {
            msg.write(&mut buf).unwrap();
        }
        // Null params are omitted on the wire and restore as null.
        let mut no_params = Vec::new();
        Message::Request(Request::new(RequestId::from(11), "shutdown".into(), ()))
            .write(&mut no_params)
            .unwrap();
        assert!(!String::from_utf8_lossy(&no_params).contains("params"));

        let mut cursor = Cursor::new(buf);
        match Message::read(&mut cursor).unwrap().unwrap() {
            Message::Request(req) => {
                assert_eq!(req.id, RequestId::from("req-7".to_string()));
                assert_eq!(req.method, "textDocument/hover");
                assert_eq!(req.params, json!({"line": 1}));
            }
            other => panic!("expected request, got {other:?}"),
        }
        match Message::read(&mut cursor).unwrap().unwrap() {
            Message::Notification(notif) => {
                assert_eq!(notif.method, "textDocument/didOpen");
                assert_eq!(notif.params, json!({"text": "héllo"}));
            }
            other => panic!("expected notification, got {other:?}"),
        }
        match Message::read(&mut cursor).unwrap().unwrap() {
            Message::Response(resp) => {
                assert_eq!(resp.id, RequestId::from(9));
                match resp.response_result {
                    Ok(result) => assert_eq!(result, json!({"contents": "ok"})),
                    Err(err) => panic!("expected ok response, got error {err:?}"),
                }
            }
            other => panic!("expected response, got {other:?}"),
        }
        match Message::read(&mut cursor).unwrap().unwrap() {
            Message::Response(resp) => {
                assert_eq!(resp.id, RequestId::from(10));
                match resp.response_result {
                    Ok(result) => panic!("expected error response, got {result:?}"),
                    Err(err) => {
                        assert_eq!(err.code, -32602);
                        assert_eq!(err.message, "invalid params");
                        assert!(err.data.is_none());
                    }
                }
            }
            other => panic!("expected error response, got {other:?}"),
        }
        assert!(Message::read(&mut cursor).unwrap().is_none());
        let mut cursor = Cursor::new(no_params);
        match Message::read(&mut cursor).unwrap().unwrap() {
            Message::Request(req) => {
                assert_eq!(req.id, RequestId::from(11));
                assert_eq!(req.params, Value::Null);
            }
            other => panic!("expected request, got {other:?}"),
        }
    }

    #[test]
    fn capabilities_default_permissive_and_explicit_false() {
        let default = ServerCapabilities::default();
        assert_eq!(ServerCapabilities::parse(None), default);
        assert_eq!(ServerCapabilities::parse(Some(&Value::Null)), default);
        assert_eq!(ServerCapabilities::parse(Some(&json!({}))), default);
        let missing_sync = ServerCapabilities::parse(Some(&json!({"hoverProvider": true})));
        assert_eq!(missing_sync.sync_kind, TextDocumentSyncKind::Incremental);
        assert!(missing_sync.open_close);
        assert!(missing_sync.save);
        assert!(missing_sync.hover);

        let disabled = ServerCapabilities::parse(Some(&json!({
            "completionProvider": false,
            "signatureHelpProvider": false,
            "onTypeFormattingProvider": false,
            "hoverProvider": false,
            "definitionProvider": false,
            "referencesProvider": false,
            "documentSymbolProvider": false,
            "workspaceSymbolProvider": false,
            "documentFormattingProvider": false,
            "documentRangeFormattingProvider": false,
            "renameProvider": false,
            "codeActionProvider": false,
            "executeCommandProvider": false,
            "documentHighlightProvider": false,
            "documentLinkProvider": false,
            "colorProvider": false,
            "selectionRangeProvider": false,
            "foldingRangeProvider": false,
            "inlayHintProvider": false,
            "codeLensProvider": false
        })));
        assert!(!disabled.completion.enabled);
        assert!(!disabled.signature_help.enabled);
        assert!(!disabled.on_type_formatting.enabled);
        assert!(!disabled.hover);
        assert!(!disabled.definition);
        assert!(!disabled.references);
        assert!(!disabled.document_symbol);
        assert!(!disabled.workspace_symbol);
        assert!(!disabled.formatting);
        assert!(!disabled.range_formatting);
        assert!(!disabled.rename);
        assert!(!disabled.code_action);
        assert!(!disabled.execute_command);
        assert!(!disabled.document_highlight);
        assert!(!disabled.document_link);
        assert!(!disabled.document_color);
        assert!(!disabled.selection_range);
        assert!(!disabled.folding_range);
        assert!(!disabled.inlay_hint);
        assert!(!disabled.inlay_hint_resolve);
        assert!(!disabled.code_lens);
        assert!(!disabled.code_lens_resolve);
    }

    #[test]
    fn linked_editing_capability_and_client_params() {
        assert!(ServerCapabilities::default().linked_editing);
        assert!(ServerCapabilities::parse(Some(&json!({}))).linked_editing);
        assert!(
            ServerCapabilities::parse(Some(&json!({"linkedEditingRangeProvider": true})))
                .linked_editing
        );
        assert!(
            ServerCapabilities::parse(Some(&json!({
                "linkedEditingRangeProvider": {"workDoneProgress": true}
            })))
            .linked_editing
        );

        let typed_false = ServerCapabilities::parse(Some(&json!({
            "linkedEditingRangeProvider": false
        })));
        assert!(!typed_false.linked_editing);

        let raw_false = ServerCapabilities::parse(Some(&json!({
            "hoverProvider": "invalid-for-typed-parse",
            "linkedEditingRangeProvider": false
        })));
        assert!(!raw_false.linked_editing);

        let raw_true = ServerCapabilities::parse(Some(&json!({
            "hoverProvider": "invalid-for-typed-parse",
            "linkedEditingRangeProvider": {"workDoneProgress": true}
        })));
        assert!(raw_true.linked_editing);

        let spec = ServerSpec {
            language_id: "rust".into(),
            command: vec!["mock-lsp".into()],
            root: None,
        };
        let params = initialize_params(&spec);
        let text_document = params.capabilities.text_document.as_ref().unwrap();
        let linked = text_document.linked_editing_range.as_ref().unwrap();
        assert_eq!(linked.dynamic_registration, Some(false));
        let value = serde_json::to_value(&params).unwrap();
        assert_eq!(
            value["capabilities"]["textDocument"]["linkedEditingRange"]["dynamicRegistration"],
            json!(false)
        );
    }

    #[test]
    fn call_and_type_hierarchy_capabilities_and_client_params() {
        let default = ServerCapabilities::default();
        assert!(default.call_hierarchy);
        assert!(default.type_hierarchy);
        assert!(ServerCapabilities::parse(Some(&json!({}))).call_hierarchy);
        assert!(ServerCapabilities::parse(Some(&json!({}))).type_hierarchy);
        assert!(
            ServerCapabilities::parse(Some(&json!({"callHierarchyProvider": true}))).call_hierarchy
        );
        assert!(
            ServerCapabilities::parse(Some(&json!({
                "callHierarchyProvider": {"workDoneProgress": true},
                "typeHierarchyProvider": {"workDoneProgress": true}
            })))
            .call_hierarchy
        );
        assert!(
            ServerCapabilities::parse(Some(&json!({
                "typeHierarchyProvider": {"workDoneProgress": true}
            })))
            .type_hierarchy
        );

        let typed_false = ServerCapabilities::parse(Some(&json!({
            "callHierarchyProvider": false,
            "typeHierarchyProvider": false
        })));
        assert!(!typed_false.call_hierarchy);
        assert!(!typed_false.type_hierarchy);

        let raw_false = ServerCapabilities::parse(Some(&json!({
            "hoverProvider": "invalid-for-typed-parse",
            "callHierarchyProvider": false,
            "typeHierarchyProvider": false
        })));
        assert!(!raw_false.call_hierarchy);
        assert!(!raw_false.type_hierarchy);

        let raw_true = ServerCapabilities::parse(Some(&json!({
            "hoverProvider": "invalid-for-typed-parse",
            "callHierarchyProvider": {"workDoneProgress": true},
            "typeHierarchyProvider": true
        })));
        assert!(raw_true.call_hierarchy);
        assert!(raw_true.type_hierarchy);

        let spec = ServerSpec {
            language_id: "rust".into(),
            command: vec!["mock-lsp".into()],
            root: None,
        };
        let params = initialize_params(&spec);
        let text_document = params.capabilities.text_document.as_ref().unwrap();
        assert_eq!(
            text_document
                .call_hierarchy
                .as_ref()
                .unwrap()
                .dynamic_registration,
            Some(false)
        );
        assert_eq!(
            text_document
                .type_hierarchy
                .as_ref()
                .unwrap()
                .dynamic_registration,
            Some(false)
        );
        let value = serde_json::to_value(&params).unwrap();
        assert_eq!(
            value["capabilities"]["textDocument"]["callHierarchy"]["dynamicRegistration"],
            json!(false)
        );
        assert_eq!(
            value["capabilities"]["textDocument"]["typeHierarchy"]["dynamicRegistration"],
            json!(false)
        );
    }

    #[test]
    fn parses_call_and_type_hierarchy_results() {
        let item = json!({
            "name": "caller",
            "kind": 12,
            "detail": "fn caller()",
            "uri": "file:///tmp/main.rs",
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 2, "character": 1}},
            "selectionRange": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 9}},
            "data": {"opaque": [1, 2, 3]}
        });
        let prepared = parse_call_hierarchy_items(&json!([
            item.clone(),
            {"name": "", "kind": 12, "uri": "file:///tmp/bad.rs",
             "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
             "selectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}},
            "not-an-item"
        ]));
        assert_eq!(prepared.len(), 1);
        assert_eq!(prepared[0].name, "caller");
        assert_eq!(prepared[0].detail, "fn caller()");
        assert_eq!(prepared[0].kind, 12);
        assert_eq!(prepared[0].path, Some(PathBuf::from("/tmp/main.rs")));
        assert_eq!(prepared[0].selection.start.character, 3);
        assert_eq!(prepared[0].raw, item);

        let incoming = parse_call_hierarchy_incoming(&json!([{
            "from": item.clone(),
            "fromRanges": [
                {"start": {"line": 3, "character": 1}, "end": {"line": 3, "character": 2}},
                {"start": {"line": 4, "character": 0}, "end": {"line": 4, "character": 1}}
            ]
        }]));
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].item.name, "caller");
        assert_eq!(incoming[0].ranges.len(), 2);
        assert_eq!(incoming[0].item.raw, item);

        let outgoing = parse_call_hierarchy_outgoing(&json!([{
            "to": item.clone(),
            "fromRanges": [
                {"start": {"line": 5, "character": 0}, "end": {"line": 5, "character": 1}}
            ]
        }]));
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].item.name, "caller");
        assert_eq!(outgoing[0].ranges.len(), 1);

        let type_item = json!({
            "name": "Derived",
            "kind": 5,
            "uri": "file:///tmp/types.rs",
            "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 20}},
            "selectionRange": {"start": {"line": 1, "character": 7}, "end": {"line": 1, "character": 14}},
            "data": "opaque"
        });
        let types = parse_type_hierarchy_items(&json!([type_item.clone(), {"name": "bad"}]));
        assert_eq!(types.len(), 1);
        assert_eq!(types[0].name, "Derived");
        assert_eq!(types[0].path, Some(PathBuf::from("/tmp/types.rs")));
        assert_eq!(types[0].raw, type_item);

        assert!(parse_call_hierarchy_items(&Value::Null).is_empty());
        assert!(parse_call_hierarchy_incoming(&json!({})).is_empty());
        assert!(parse_type_hierarchy_items(&json!([])).is_empty());

        let many: Vec<Value> = (0..MAX_HIERARCHY_ITEMS + 5)
            .map(|i| {
                json!({
                    "name": format!("item{i}"),
                    "kind": 12,
                    "uri": "file:///tmp/many.rs",
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                    "selectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}
                })
            })
            .collect();
        assert_eq!(
            parse_call_hierarchy_items(&json!(many)).len(),
            MAX_HIERARCHY_ITEMS
        );
    }

    #[test]
    fn parses_linked_editing_ranges() {
        let with_pattern = parse_linked_editing_ranges(&json!({
            "ranges": [
                {"start": {"line": 0, "character": 4}, "end": {"line": 0, "character": 7}},
                {"start": {"line": 2, "character": 1}, "end": {"line": 2, "character": 4}}
            ],
            "wordPattern": " [A-Za-z_]+ "
        }))
        .unwrap();
        assert_eq!(with_pattern.ranges.len(), 2);
        assert_eq!(
            with_pattern.ranges[0],
            LspRange {
                start: LspPosition { line: 0, character: 4 },
                end: LspPosition { line: 0, character: 7 },
            }
        );
        assert_eq!(with_pattern.ranges[1].start.line, 2);
        assert_eq!(with_pattern.word_pattern.as_deref(), Some(" [A-Za-z_]+ "));

        let without_pattern = parse_linked_editing_ranges(&json!({
            "ranges": [
                {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}
            ]
        }))
        .unwrap();
        assert_eq!(without_pattern.ranges.len(), 1);
        assert_eq!(without_pattern.word_pattern, None);

        let empty_pattern = parse_linked_editing_ranges(&json!({
            "ranges": [
                {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}
            ],
            "wordPattern": ""
        }))
        .unwrap();
        assert_eq!(empty_pattern.word_pattern, None);

        assert!(parse_linked_editing_ranges(&Value::Null).is_none());
        assert!(parse_linked_editing_ranges(&json!([])).is_none());
        assert!(parse_linked_editing_ranges(&json!({})).is_none());
        assert!(parse_linked_editing_ranges(&json!({"ranges": []})).is_none());
        assert!(parse_linked_editing_ranges(&json!({
            "ranges": [
                {"start": {"line": 2, "character": 5}, "end": {"line": 2, "character": 1}}
            ]
        }))
        .is_none());
        assert!(parse_linked_editing_ranges(&json!({"ranges": ["invalid"]})).is_none());

        let filtered = parse_linked_editing_ranges(&json!({
            "ranges": [
                {"start": {"line": 4, "character": 2}, "end": {"line": 4, "character": 1}},
                {"start": {"line": 1, "character": 3}, "end": {"line": 1, "character": 6}},
                {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}
            ]
        }))
        .unwrap();
        assert_eq!(filtered.ranges.len(), 2);
        assert_eq!(filtered.ranges[0].start, LspPosition { line: 1, character: 3 });
        assert_eq!(filtered.ranges[1].start, LspPosition { line: 0, character: 0 });

        let many: Vec<Value> = (0..MAX_LINKED_EDITING_RANGES + 8)
            .map(|i| {
                json!({
                    "start": {"line": i, "character": 0},
                    "end": {"line": i, "character": 2}
                })
            })
            .collect();
        let truncated = parse_linked_editing_ranges(&json!({"ranges": many})).unwrap();
        assert_eq!(truncated.ranges.len(), MAX_LINKED_EDITING_RANGES);
        assert_eq!(truncated.ranges[0].start.line, 0);
        assert_eq!(
            truncated.ranges[MAX_LINKED_EDITING_RANGES - 1].start.line as usize,
            MAX_LINKED_EDITING_RANGES - 1
        );
    }

    #[test]
    fn parses_inlay_hint_and_code_lens_capabilities() {
        let actions = ServerCapabilities::parse(Some(&json!({
            "codeActionProvider": {"resolveProvider": true}
        })));
        assert!(actions.code_action);
        assert!(actions.code_action_resolve);

        let no_resolve = ServerCapabilities::parse(Some(&json!({
            "codeActionProvider": true
        })));
        assert!(no_resolve.code_action);
        assert!(!no_resolve.code_action_resolve);

        let hints = ServerCapabilities::parse(Some(&json!({
            "inlayHintProvider": {"resolveProvider": true}
        })));
        assert!(hints.inlay_hint);
        assert!(hints.inlay_hint_resolve);

        let lenses = ServerCapabilities::parse(Some(&json!({
            "codeLensProvider": {"resolveProvider": true}
        })));
        assert!(lenses.code_lens);
        assert!(lenses.code_lens_resolve);

        let simple = ServerCapabilities::parse(Some(&json!({
            "inlayHintProvider": true,
            "codeLensProvider": {"resolveProvider": false}
        })));
        assert!(simple.inlay_hint);
        assert!(!simple.inlay_hint_resolve);
        assert!(simple.code_lens);
        assert!(!simple.code_lens_resolve);
    }

    #[test]
    fn parses_semantic_tokens_capability_and_legend() {
        let disabled = ServerCapabilities::parse(Some(&json!({
            "semanticTokensProvider": false
        })));
        assert!(!disabled.semantic_tokens.enabled);

        let enabled = ServerCapabilities::parse(Some(&json!({
            "semanticTokensProvider": {
                "legend": {
                    "tokenTypes": ["keyword", "variable", "function"],
                    "tokenModifiers": ["declaration", "deprecated"]
                },
                "full": {"delta": true},
                "range": true
            }
        })));
        assert!(enabled.semantic_tokens.enabled);
        assert!(enabled.semantic_tokens.full);
        assert!(enabled.semantic_tokens.delta);
        assert_eq!(enabled.semantic_tokens.type_name(1), Some("variable"));
        assert_eq!(enabled.semantic_tokens.type_name(9), None);
        assert_eq!(
            enabled.semantic_tokens.token_modifiers,
            vec!["declaration".to_string(), "deprecated".to_string()]
        );

        let no_full = ServerCapabilities::parse(Some(&json!({
            "semanticTokensProvider": {
                "legend": {"tokenTypes": [], "tokenModifiers": []},
                "full": false
            }
        })));
        assert!(no_full.semantic_tokens.enabled);
        assert!(!no_full.semantic_tokens.full);
    }

    #[test]
    fn capabilities_parse_sync_nuances_and_triggers() {
        let full = ServerCapabilities::parse(Some(&json!({"textDocumentSync": 1})));
        assert_eq!(full.sync_kind, TextDocumentSyncKind::Full);
        assert!(full.open_close);
        assert!(full.save);

        let none = ServerCapabilities::parse(Some(&json!({"textDocumentSync": 0})));
        assert_eq!(none.sync_kind, TextDocumentSyncKind::None);

        let incremental = ServerCapabilities::parse(Some(&json!({"textDocumentSync": 2})));
        assert_eq!(incremental.sync_kind, TextDocumentSyncKind::Incremental);

        let unknown_kind = ServerCapabilities::parse(Some(&json!({"textDocumentSync": 99})));
        assert_eq!(unknown_kind.sync_kind, TextDocumentSyncKind::Incremental);

        let null_open_close = ServerCapabilities::parse(Some(&json!({
            "textDocumentSync": {"change": 1, "openClose": null}
        })));
        assert_eq!(null_open_close.sync_kind, TextDocumentSyncKind::Full);
        assert!(!null_open_close.open_close);
        assert!(null_open_close.save);

        let null_save = ServerCapabilities::parse(Some(&json!({
            "textDocumentSync": {"openClose": true, "save": null}
        })));
        assert_eq!(null_save.sync_kind, TextDocumentSyncKind::Incremental);
        assert!(null_save.open_close);
        assert!(!null_save.save);

        let false_sync = ServerCapabilities::parse(Some(&json!({
            "textDocumentSync": {"change": 2, "openClose": false, "save": false}
        })));
        assert_eq!(false_sync.sync_kind, TextDocumentSyncKind::Incremental);
        assert!(!false_sync.open_close);
        assert!(!false_sync.save);

        let include_text = ServerCapabilities::parse(Some(&json!({
            "textDocumentSync": {"change": 1, "save": {"includeText": true}}
        })));
        assert!(include_text.save);
        assert!(include_text.save_include_text);

        let providers = ServerCapabilities::parse(Some(&json!({
            "completionProvider": {
                "triggerCharacters": [".", "::"],
                "resolveProvider": true,
                "firstTriggerCharacter": ">",
                "moreTriggerCharacter": ["#"]
            },
            "signatureHelpProvider": {
                "triggerCharacters": ["("],
                "firstTriggerCharacter": "[",
                "moreTriggerCharacter": ["<", "("]
            },
            "onTypeFormattingProvider": {
                "firstTriggerCharacter": "}",
                "moreTriggerCharacter": [";", ","]
            },
            "definitionProvider": {"workDoneProgress": true},
            "executeCommandProvider": {"commands": ["mock.run"]}
        })));
        assert!(providers.completion.enabled);
        assert_eq!(
            providers.completion.trigger_characters,
            vec![".", "::", ">", "#"]
        );
        assert!(providers.completion.resolve);
        assert_eq!(
            providers.signature_help.trigger_characters,
            vec!["(", "[", "<"]
        );
        assert_eq!(
            providers.on_type_formatting.trigger_characters,
            vec!["}", ";", ","]
        );
        assert!(providers.definition);
        assert!(providers.execute_command);
    }

    #[test]
    fn parses_diagnostics_and_severity() {
        let params = json!({
            "uri": "file:///tmp/foo%20bar.rs",
            "diagnostics": [
                {"range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}},
                 "severity": 1, "source": "rustc", "message": "mismatched types", "code": "E0308"},
                {"range": {"start": {"line": 3, "character": 0}, "end": {"line": 3, "character": 1}},
                 "message": "no severity means error"}
            ]
        });
        let (path, diags) = parse_diagnostics(&params).unwrap();
        assert_eq!(path, PathBuf::from("/tmp/foo bar.rs"));
        assert_eq!(diags.len(), 2);
        assert!(diags[0].is_error());
        assert_eq!(diags[0].source.as_deref(), Some("rustc"));
        assert_eq!(diags[0].code_text().as_deref(), Some("E0308"));
        assert_eq!(diags[1].severity_code(), 1);
    }

    #[test]
    fn diagnostics_tags_and_to_lsp_json() {
        let (_, parsed) = parse_diagnostics(&json!({
            "uri": "file:///tmp/diag.rs",
            "diagnostics": [{
                "range": {"start": {"line": 0, "character": 1}, "end": {"line": 0, "character": 4}},
                "severity": 2,
                "code": 42,
                "source": "mock",
                "message": "unused",
                "tags": [1, 2]
            }]
        }))
        .unwrap();
        let diag = &parsed[0];
        assert_eq!(diag.severity, Some(2));
        assert_eq!(diag.code, Some(json!(42)));
        assert_eq!(diag.source.as_deref(), Some("mock"));
        assert_eq!(diag.message, "unused");
        assert_eq!(diag.tags, Some(vec![1, 2]));

        let json = diag.to_lsp_json();
        assert_eq!(json["severity"], json!(2));
        assert_eq!(json["code"], json!(42));
        assert_eq!(json["source"], json!("mock"));
        assert_eq!(json["message"], json!("unused"));
        assert_eq!(json["tags"], json!([1, 2]));
        assert_eq!(json["range"]["start"]["line"], json!(0));

        let minimal = Diagnostic {
            range: LspRange {
                start: LspPosition { line: 3, character: 0 },
                end: LspPosition { line: 3, character: 2 },
            },
            severity: None,
            code: None,
            source: None,
            message: "plain".into(),
            tags: None,
        };
        let json = minimal.to_lsp_json();
        let object = json.as_object().unwrap();
        assert_eq!(json["message"], json!("plain"));
        assert_eq!(json["range"]["start"]["line"], json!(3));
        assert!(object.get("severity").is_none());
        assert!(object.get("code").is_none());
        assert!(object.get("source").is_none());
        assert!(object.get("tags").is_none());
    }

    #[test]
    fn parses_completions_hover_locations_and_edits() {
        let comp = json!({
            "isIncomplete": false,
            "items": [
                {"label": "alpha_fn", "kind": 3, "detail": "fn() -> i32", "insertText": "alpha_fn()",
                 "documentation": {"kind": "markdown", "value": "Does alpha."}},
                {"label": "beta", "filterText": "beta", "textEdit": {
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}},
                    "newText": "beta_fn"}}
            ]
        });
        let items = parse_completion(&comp);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].label, "alpha_fn");
        assert_eq!(items[0].insert_text, "alpha_fn()");
        assert_eq!(items[0].detail, "fn() -> i32");
        assert_eq!(items[0].documentation, "Does alpha.");
        assert_eq!(items[0].kind, Some(3));
        assert_eq!(items[1].insert_text, "beta");
        assert!(items[1].text_edit.is_some());

        let hover = parse_hover(&json!({"contents": {"kind": "markdown", "value": "`fn x()`"}})).unwrap();
        assert_eq!(hover, "`fn x()`");
        assert!(parse_hover(&json!({"contents": []})).is_none());

        let locs = parse_locations(&json!([
            {"uri": "file:///tmp/a.rs", "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 6}}},
            {"targetUri": "file:///tmp/b.rs", "targetSelectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}
        ]));
        assert_eq!(locs.len(), 2);
        assert_eq!(locs[0].path, PathBuf::from("/tmp/a.rs"));
        assert_eq!(locs[0].range.start, LspPosition { line: 2, character: 4 });
        assert_eq!(locs[1].path, PathBuf::from("/tmp/b.rs"));
        let single = parse_locations(&json!({"uri": "file:///tmp/c.rs", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}}));
        assert_eq!(single.len(), 1);

        let edits = parse_text_edits(&json!([
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 2}}, "newText": "x"}
        ]));
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, "x");
        assert_eq!(edits[0].range.end.line, 1);
    }

    #[test]
    fn completion_capability_parses_resolve_and_commit_characters() {
        let caps = ServerCapabilities::parse(Some(&json!({
            "completionProvider": {
                "triggerCharacters": [".", "::"],
                "allCommitCharacters": [".", ";", "."],
                "resolveProvider": true
            }
        })));
        assert!(caps.completion.enabled);
        assert_eq!(caps.completion.trigger_characters, vec![".", "::"]);
        assert_eq!(caps.completion.all_commit_characters, vec![".", ";"]);
        assert!(caps.completion.resolve);

        let raw_only = ServerCapabilities::parse(Some(&json!({
            "completionProvider": {
                "triggerCharacters": [{"bad": 1}],
                "allCommitCharacters": [":", ":", ","],
                "resolveProvider": true
            }
        })));
        assert_eq!(raw_only.completion.all_commit_characters, vec![":", ","]);
        assert!(raw_only.completion.resolve);

        let disabled = ServerCapabilities::parse(Some(&json!({
            "completionProvider": false
        })));
        assert!(!disabled.completion.enabled);
        assert!(!disabled.completion.resolve);
        assert!(disabled.completion.all_commit_characters.is_empty());
    }

    #[test]
    fn completion_item_defaults_and_resolve_roundtrip() {
        let (items, incomplete) = parse_completion_list(&json!({
            "isIncomplete": false,
            "itemDefaults": {
                "commitCharacters": [".", ","],
                "insertTextFormat": 2,
                "data": {"id": 7},
                "editRange": {
                    "insert": {"start": {"line": 0, "character": 2}, "end": {"line": 0, "character": 3}},
                    "replace": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}
                }
            },
            "items": [
                {
                    "label": "snip",
                    "labelDetails": {"detail": "()", "description": "fn"},
                    "kind": 3,
                    "preselect": true,
                    "deprecated": true,
                    "tags": [1],
                    "textEditText": "snip($0)"
                },
                {
                    "label": "override",
                    "insertTextFormat": 1,
                    "commitCharacters": [";"],
                    "data": {"id": 8}
                }
            ]
        }));
        assert!(!incomplete);
        assert_eq!(items.len(), 2);
        let snip = &items[0];
        assert_eq!(snip.label_detail, "()");
        assert_eq!(snip.label_description, "fn");
        assert_eq!(snip.insert_text_format, 2);
        assert_eq!(snip.commit_characters, vec![".", ","]);
        assert_eq!(snip.data, Some(json!({"id": 7})));
        assert!(snip.preselected);
        assert!(snip.deprecated);
        assert_eq!(snip.tags, vec![1]);
        let edit = snip.text_edit.as_ref().unwrap();
        assert_eq!(edit.new_text, "snip($0)");
        assert_eq!(edit.insert_range.start, LspPosition { line: 0, character: 2 });
        assert_eq!(
            edit.replace_range,
            Some(LspRange {
                start: LspPosition { line: 0, character: 0 },
                end: LspPosition { line: 0, character: 3 },
            })
        );

        let override_item = &items[1];
        assert_eq!(override_item.insert_text_format, 1);
        assert_eq!(override_item.commit_characters, vec![";"]);
        assert_eq!(override_item.data, Some(json!({"id": 8})));
        let override_edit = override_item.text_edit.as_ref().unwrap();
        assert_eq!(override_edit.new_text, "override");
        assert_eq!(
            override_edit.replace_range,
            Some(LspRange {
                start: LspPosition { line: 0, character: 0 },
                end: LspPosition { line: 0, character: 3 },
            })
        );

        let resolved = parse_completion_item(&json!({
            "label": "snip",
            "detail": "resolved detail",
            "documentation": {"kind": "markdown", "value": "Resolved docs"},
            "additionalTextEdits": [{
                "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 1}},
                "newText": "x"
            }],
            "command": {"title": "Run", "command": "mock.run", "arguments": [1]}
        }))
        .unwrap();
        assert_eq!(resolved.detail, "resolved detail");
        assert_eq!(resolved.documentation, "Resolved docs");
        assert_eq!(resolved.additional_text_edits.len(), 1);
        assert_eq!(resolved.command, Some(CompletionCommand {
            title: "Run".into(),
            command: "mock.run".into(),
            arguments: vec![json!(1)],
        }));

        let mut item = snip.clone();
        item.detail = "plain".into();
        let payload = completion_item_to_resolve_value(&item);
        assert_eq!(payload["label"], "snip");
        assert_eq!(payload["data"]["id"], 7);
        assert_eq!(payload["labelDetails"]["detail"], "()");
        assert_eq!(payload["commitCharacters"], json!([".", ","]));
        assert_eq!(payload["insertTextFormat"], 2);
        assert_eq!(payload["textEdit"]["newText"], "snip($0)");
        assert_eq!(payload["textEdit"]["insert"]["start"]["character"], 2);
        assert_eq!(payload["textEdit"]["replace"]["end"]["character"], 3);
    }

    #[test]
    fn parses_completion_list_incomplete_and_malformed_items() {
        let (items, incomplete) = parse_completion_list(&json!({
            "isIncomplete": true,
            "items": [{
                "label": "insert_replace",
                "textEdit": {
                    "newText": "replacement",
                    "insert": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 4}},
                    "replace": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 8}}
                }
            }]
        }));
        assert!(incomplete);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "insert_replace");
        assert_eq!(items[0].insert_text, "insert_replace");
        let edit = items[0].text_edit.as_ref().unwrap();
        assert_eq!(
            edit.insert_range,
            LspRange {
                start: LspPosition { line: 1, character: 2 },
                end: LspPosition { line: 1, character: 4 },
            }
        );
        assert_eq!(
            edit.replace_range,
            Some(LspRange {
                start: LspPosition { line: 1, character: 0 },
                end: LspPosition { line: 1, character: 8 },
            })
        );
        assert_eq!(edit.new_text, "replacement");

        let (items, incomplete) = parse_completion_list(&json!({
            "isIncomplete": false,
            "items": [
                {"label": "legacy", "insertText": "legacy()", "command": "legacy.run", "arguments": [1, "x"]},
                {"label": "empty_command", "command": "", "arguments": [true]},
                {"detail": "missing label"},
                {"label": "still_ok", "kind": 3, "documentation": "docs"}
            ]
        }));
        assert!(!incomplete);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].label, "legacy");
        assert_eq!(items[0].insert_text, "legacy()");
        assert_eq!(
            items[0].command,
            Some(CompletionCommand {
                title: "legacy.run".into(),
                command: "legacy.run".into(),
                arguments: vec![json!(1), json!("x")],
            })
        );
        assert_eq!(items[1].label, "empty_command");
        assert_eq!(items[1].command, None);
        assert_eq!(items[2].label, "still_ok");
        assert_eq!(items[2].kind, Some(3));
        assert_eq!(items[2].documentation, "docs");
    }

    #[test]
    fn parses_signature_help_and_parameter_offsets() {
        let help = parse_signature_help(&json!({
            "signatures": [
                {
                    "label": "fn f(a: i32, b: str) -> bool",
                    "documentation": {"kind": "markdown", "value": "Does **f**."},
                    "parameters": [
                        {"label": [5, 11], "documentation": "first"},
                        {"label": "b: str", "documentation": {"value": "second"}}
                    ],
                    "activeParameter": 1
                },
                {"label": "fn f() -> bool", "parameters": []}
            ],
            "activeSignature": 0,
            "activeParameter": 1
        }))
        .unwrap();
        assert_eq!(help.active_signature, 0);
        assert_eq!(help.active_parameter, 1);
        assert_eq!(help.signatures.len(), 2);
        assert_eq!(help.signatures[0].label, "fn f(a: i32, b: str) -> bool");
        assert_eq!(help.signatures[0].documentation, "Does **f**.");
        assert_eq!(help.signatures[0].parameters[0].label, "a: i32");
        assert_eq!(help.signatures[0].parameters[0].documentation, "first");
        assert_eq!(help.signatures[0].parameters[1].label, "b: str");
        assert_eq!(help.signatures[0].parameters[1].documentation, "second");
        assert_eq!(help.signatures[0].active_parameter, Some(1));
        let clamped = parse_signature_help(&json!({
            "signatures": [{"label": "only"}],
            "activeSignature": 99,
            "activeParameter": 99
        }))
        .unwrap();
        assert_eq!(clamped.active_signature, 0);
        assert_eq!(clamped.active_parameter, 99);
        assert!(parse_signature_help(&json!({"signatures": []})).is_none());
    }

    #[test]
    fn parses_and_normalizes_folding_ranges() {
        let ranges = parse_folding_ranges(
            &json!([
                {"start": 5, "end": 9},
                {"startLine": 1, "endLine": 2, "kind": "region"},
                {"start": 1, "end": 4},
                {"startLine": 3, "endLine": 3},
                {"start": 2, "end": 1},
                {"startLine": 20, "endLine": 25},
                {"start": 0, "end": 99},
                {"startLine": 6, "endLine": 9, "kind": "imports"}
            ]),
            8,
        );
        assert_eq!(ranges, vec![(0, 7), (1, 4), (5, 7), (6, 7)]);
        let standard = parse_folding_ranges(
            &json!([
                {"startLine": 4, "endLine": 7},
                {"startLine": 1, "endLine": 3, "kind": "comment"},
                {"startLine": 2, "endLine": 3}
            ]),
            6,
        );
        assert_eq!(standard, vec![(1, 3), (2, 3), (4, 5)]);
        assert!(parse_folding_ranges(&json!(null), 8).is_empty());
        assert!(parse_folding_ranges(&json!([{"start": 0, "end": 2}]), 1).is_empty());
    }

    #[test]
    fn client_handshakes_with_mock_server() {
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("support")
            .join("mock_lsp.py");
        if !command_available("python3") {
            return;
        }
        let spec = ServerSpec {
            language_id: "rust".into(),
            command: vec![
                "python3".into(),
                script.to_string_lossy().into_owned(),
            ],
            root: Some(std::env::temp_dir()),
        };
        let (tx, rx) = std::sync::mpsc::channel::<LspEvent>();
        let callback: LspCallback = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let client = LspClient::start(&spec, callback).unwrap();
        let mut initialized = false;
        let mut started = 0usize;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(LspEvent::Started { .. }) => started += 1,
                Ok(LspEvent::Initialized) => {
                    initialized = true;
                    break;
                }
                Ok(LspEvent::Log { message, .. }) => {
                    assert!(!message.is_empty());
                }
                Ok(LspEvent::Failed { error }) => panic!("server failed: {error}"),
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(initialized, "client did not initialize");
        // No duplicate Started event may follow the synchronous one.
        let drain_until = std::time::Instant::now() + std::time::Duration::from_millis(100);
        while std::time::Instant::now() < drain_until {
            match rx.recv_timeout(std::time::Duration::from_millis(10)) {
                Ok(LspEvent::Started { .. }) => started += 1,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert_eq!(started, 1, "LspClient::start emitted Started {started} times");
        assert!(client.is_initialized());
        // Diagnostics arrive after didOpen.
        client.notify(
            "textDocument/didOpen",
            json!({"textDocument": {"uri": "file:///tmp/mock_test.rs", "languageId": "rust", "version": 1, "text": "let ERROR = 1;\n// warnme\n"}}),
        );
        let mut diags: Option<Vec<Diagnostic>> = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && diags.is_none() {
            if let Ok(LspEvent::Diagnostics { diagnostics, .. }) =
                rx.recv_timeout(std::time::Duration::from_millis(200))
            {
                diags = Some(diagnostics);
            }
        }
        let diags = diags.expect("diagnostics");
        assert_eq!(diags.len(), 2);
        assert!(diags[0].is_error());
        assert!(diags[1].is_warning());
        // A request gets a tagged response.
        let tag = LspRequestTag::Hover {
            path: PathBuf::from("/tmp/mock_test.rs"),
            pos: Position::default(),
            version: 1,
        };
        client.request(
            "textDocument/hover",
            json!({"textDocument": {"uri": "file:///tmp/mock_test.rs"}, "position": {"line": 0, "character": 4}}),
            tag.clone(),
        );
        let mut hovered = false;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline && !hovered {
            if let Ok(LspEvent::Response { tag: t, result }) =
                rx.recv_timeout(std::time::Duration::from_millis(200))
            {
                if t == tag {
                    let text = parse_hover(&result.unwrap()).unwrap();
                    assert!(text.contains("let ERROR = 1;"), "{text}");
                    hovered = true;
                }
            }
        }
        assert!(hovered, "no hover response");
        client.shutdown();
    }

    #[test]
    fn parses_workspace_edit_changes_and_document_changes() {
        let edit = parse_workspace_edit(&json!({
            "changes": {
                "file:///tmp/a.rs": [
                    {"range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}},
                     "newText": "renamed"}
                ]
            }
        }));
        assert_eq!(edit.files.len(), 1);
        assert_eq!(edit.files[0].0, PathBuf::from("/tmp/a.rs"));
        assert_eq!(edit.files[0].1.len(), 1);
        assert_eq!(edit.files[0].1[0].new_text, "renamed");
        assert_eq!(edit.files[0].1[0].range.start, LspPosition { line: 1, character: 2 });
        assert_eq!(edit.edit_count(), 1);

        let edit = parse_workspace_edit(&json!({
            "documentChanges": [
                {
                    "textDocument": {"uri": "file:///tmp/b.rs", "version": 3},
                    "edits": [
                        {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 6}},
                         "newText": "one"},
                        {"range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 10}},
                         "newText": "two"}
                    ]
                },
                {"kind": "create", "uri": "file:///tmp/new.rs"},
                {"textDocument": {"uri": "file:///tmp/c.rs"}, "edits": []}
            ]
        }));
        assert_eq!(edit.files.len(), 1);
        assert_eq!(edit.files[0].0, PathBuf::from("/tmp/b.rs"));
        assert_eq!(edit.files[0].1.len(), 2);
        assert_eq!(edit.files[0].1[1].new_text, "two");
        assert_eq!(edit.edit_count(), 2);
        assert!(parse_workspace_edit(&json!(null)).is_empty());
    }

    #[test]
    fn parses_workspace_edit_resource_ops_versions_and_fallback() {
        let edit = parse_workspace_edit(&json!({
            "changes": {
                "file:///tmp/ignored.rs": [{
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                    "newText": "ignored"
                }]
            },
            "documentChanges": [
                {
                    "textDocument": {"uri": "file:///tmp/a.rs", "version": 4},
                    "edits": [{
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}},
                        "newText": "A"
                    }]
                },
                {
                    "kind": "create",
                    "uri": "file:///tmp/created.rs",
                    "options": {"overwrite": true, "ignoreIfExists": true}
                },
                {
                    "kind": "rename",
                    "oldUri": "file:///tmp/old.rs",
                    "newUri": "file:///tmp/new.rs",
                    "options": {"overwrite": true, "ignoreIfExists": true}
                },
                {
                    "kind": "delete",
                    "uri": "file:///tmp/deleted.rs",
                    "options": {"recursive": true, "ignoreIfNotExists": true}
                },
                {
                    "textDocument": {"uri": "file:///tmp/noversion.rs", "version": null},
                    "edits": []
                }
            ]
        }));
        assert_eq!(edit.files.len(), 1);
        assert_eq!(edit.files[0].0, PathBuf::from("/tmp/a.rs"));
        assert_eq!(edit.files[0].1.len(), 1);
        assert_eq!(edit.files[0].1[0].new_text, "A");
        assert_eq!(edit.versions.get(&PathBuf::from("/tmp/a.rs")), Some(&4));
        assert!(!edit.versions.contains_key(&PathBuf::from("/tmp/noversion.rs")));
        assert_eq!(
            edit.resource_operations,
            vec![
                ResourceOperation {
                    kind: ResourceOperationKind::Create,
                    path: PathBuf::from("/tmp/created.rs"),
                    new_path: None,
                    overwrite: true,
                    ignore_if_exists: true,
                    ignore_if_not_exists: false,
                    recursive: false,
                },
                ResourceOperation {
                    kind: ResourceOperationKind::Rename,
                    path: PathBuf::from("/tmp/old.rs"),
                    new_path: Some(PathBuf::from("/tmp/new.rs")),
                    overwrite: true,
                    ignore_if_exists: true,
                    ignore_if_not_exists: false,
                    recursive: false,
                },
                ResourceOperation {
                    kind: ResourceOperationKind::Delete,
                    path: PathBuf::from("/tmp/deleted.rs"),
                    new_path: None,
                    overwrite: false,
                    ignore_if_exists: false,
                    ignore_if_not_exists: true,
                    recursive: true,
                },
            ]
        );
        assert_eq!(edit.edit_count(), 1);
        assert!(!edit.is_empty());

        // Malformed typed payload falls back per item so valid edits survive.
        let fallback = parse_workspace_edit(&json!({
            "documentChanges": [
                {
                    "textDocument": {"uri": "file:///tmp/fallback.rs", "version": 7},
                    "edits": [
                        {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "newText": "ok"},
                        {"range": "bad", "newText": "broken"}
                    ]
                },
                {"kind": "create", "uri": "file:///tmp/fallback_new.rs"}
            ]
        }));
        assert_eq!(fallback.files.len(), 1);
        assert_eq!(fallback.files[0].0, PathBuf::from("/tmp/fallback.rs"));
        assert_eq!(fallback.files[0].1.len(), 1);
        assert_eq!(fallback.files[0].1[0].new_text, "ok");
        assert_eq!(fallback.versions.get(&PathBuf::from("/tmp/fallback.rs")), Some(&7));
        assert_eq!(fallback.resource_operations.len(), 1);
        assert_eq!(fallback.resource_operations[0].kind, ResourceOperationKind::Create);
    }

    #[test]
    fn parses_code_actions_with_edits_and_commands() {
        let actions = parse_code_actions(&json!([
            {
                "title": "Replace with FORMATTED",
                "kind": "quickfix",
                "isPreferred": true,
                "edit": {
                    "documentChanges": [{
                        "textDocument": {"uri": "file:///tmp/a.rs"},
                        "edits": [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}, "newText": "X"}]
                    }]
                }
            },
            {
                "title": "Run Mock Command",
                "command": "mock.run",
                "arguments": ["arg-1"]
            },
            {
                "title": "Plain Command",
                "command": {"title": "Plain Command", "command": "mock.plain", "arguments": [1, true]}
            },
            {"title": "No-op action", "kind": "quickfix"}
        ]));
        assert_eq!(actions.len(), 3);
        assert_eq!(actions[0].title, "Replace with FORMATTED");
        assert_eq!(actions[0].kind.as_deref(), Some("quickfix"));
        assert!(actions[0].is_preferred);
        assert_eq!(actions[0].edit.as_ref().unwrap().edit_count(), 1);
        assert!(actions[0].command.is_none());
        assert_eq!(
            actions[1].command,
            Some(("mock.run".to_string(), vec![json!("arg-1")]))
        );
        assert_eq!(
            actions[2].command,
            Some(("mock.plain".to_string(), vec![json!(1), json!(true)]))
        );
        assert!(parse_code_actions(&json!(null)).is_empty());
        let unresolved = parse_code_action(&json!({
            "title": "Resolve me",
            "kind": "quickfix",
            "data": {"id": 7}
        }))
        .expect("unresolved action with data should be retained");
        assert!(unresolved.edit.is_none());
        assert!(unresolved.command.is_none());
        assert_eq!(unresolved.data, Some(json!({"id": 7})));
        assert!(parse_code_action(&json!({"title": "No-op"})).is_none());
    }

    #[test]
    fn parses_hierarchical_and_flat_document_symbols() {
        let result = json!([
            {"name": "main", "kind": 12, "range": {"start": {"line": 0, "character": 0}, "end": {"line": 5, "character": 1}},
             "selectionRange": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 7}},
             "children": [
                 {"name": "x", "kind": 13, "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 9}},
                  "selectionRange": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 5}}}
             ]},
            {"name": "Foo", "kind": 23, "location": {"uri": "file:///tmp/other.rs",
              "range": {"start": {"line": 10, "character": 0}, "end": {"line": 12, "character": 0}}}}
        ]);
        let syms = parse_symbols(&result, Some("file:///tmp/main.rs"));
        assert_eq!(syms.len(), 3);
        assert_eq!(syms[0].name, "main");
        assert_eq!(syms[0].path, PathBuf::from("/tmp/main.rs"));
        assert_eq!(syms[0].selection.start, LspPosition { line: 0, character: 3 });
        assert_eq!(syms[0].detail, "function");
        assert_eq!(syms[1].name, "x");
        assert_eq!(syms[1].detail, "main");
        assert_eq!(syms[1].kind, 13);
        assert_eq!(syms[2].name, "Foo");
        assert_eq!(syms[2].path, PathBuf::from("/tmp/other.rs"));
        assert_eq!(syms[2].detail, "struct");
    }

    #[test]
    fn bounds_completion_hover_and_symbol_payloads() {
        let items: Vec<Value> = (0..MAX_COMPLETION_ITEMS + 8)
            .map(|i| json!({"label": format!("item{i}")}))
            .collect();
        let (parsed, incomplete) =
            parse_completion_list(&json!({"items": items, "isIncomplete": true}));
        assert!(incomplete);
        assert_eq!(parsed.len(), MAX_COMPLETION_ITEMS);

        let huge_command = "c".repeat(MAX_COMPLETION_COMMAND_TEXT_BYTES * 2);
        let huge_arg = "a".repeat(MAX_COMPLETION_COMMAND_ARGS_BYTES * 2);
        let (parsed, _) = parse_completion_list(&json!([{
            "label": "x".repeat(MAX_COMPLETION_LABEL_BYTES * 2),
            "detail": "d".repeat(MAX_COMPLETION_DETAIL_BYTES * 2),
            "insertText": "i".repeat(MAX_COMPLETION_TEXT_BYTES * 2),
            "filterText": "f".repeat(MAX_COMPLETION_TEXT_BYTES * 2),
            "documentation": "m".repeat(MAX_COMPLETION_TEXT_BYTES * 2),
            "command": {
                "title": huge_command,
                "command": huge_command,
                "arguments": [huge_arg, 1]
            }
        }]));
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].label.len() <= MAX_COMPLETION_LABEL_BYTES);
        assert!(parsed[0].detail.len() <= MAX_COMPLETION_DETAIL_BYTES);
        assert!(parsed[0].insert_text.len() <= MAX_COMPLETION_TEXT_BYTES);
        assert!(parsed[0].filter_text.len() <= MAX_COMPLETION_TEXT_BYTES);
        assert!(parsed[0].documentation.len() <= MAX_COMPLETION_TEXT_BYTES);
        let command = parsed[0].command.as_ref().unwrap();
        assert!(command.title.len() <= MAX_COMPLETION_COMMAND_TEXT_BYTES);
        assert!(command.command.len() <= MAX_COMPLETION_COMMAND_TEXT_BYTES);
        assert!(command.arguments.is_empty());

        let hover = parse_hover(&json!({
            "contents": {"kind": "markdown", "value": "h".repeat(MAX_HOVER_BYTES * 2)}
        }))
        .unwrap();
        assert!(hover.len() <= MAX_HOVER_BYTES);
        assert!(hover.ends_with(LSP_TRUNCATION_MARKER));
        let hover_string = parse_hover(&json!("s".repeat(MAX_HOVER_BYTES * 2))).unwrap();
        assert!(hover_string.len() <= MAX_HOVER_BYTES);

        let symbols: Vec<Value> = (0..MAX_SYMBOLS + 8)
            .map(|i| {
                json!({
                    "name": format!("sym{i}"),
                    "kind": 12,
                    "location": {
                        "uri": "file:///tmp/a.rs",
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}
                    }
                })
            })
            .collect();
        let syms = parse_symbols(&json!(symbols), Some("file:///tmp/main.rs"));
        assert_eq!(syms.len(), MAX_SYMBOLS);

        let syms = parse_symbols(
            &json!([{
                "name": "n".repeat(MAX_SYMBOL_NAME_BYTES * 2),
                "kind": 12,
                "location": {
                    "uri": "file:///tmp/a.rs",
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}
                },
                "containerName": "d".repeat(MAX_SYMBOL_DETAIL_BYTES * 2)
            }]),
            Some("file:///tmp/main.rs"),
        );
        assert!(syms[0].name.len() <= MAX_SYMBOL_NAME_BYTES);
        assert!(syms[0].detail.len() <= MAX_SYMBOL_DETAIL_BYTES);
    }

    #[test]
    fn bounded_frame_reader_roundtrips_and_rejects_oversized_frames() {
        let msg = Message::Notification(Notification::new("test/note".into(), json!({"ok": true})));
        let mut bytes = Vec::new();
        msg.write(&mut bytes).unwrap();
        let mut cursor = std::io::Cursor::new(bytes);
        let parsed = read_message_bounded(&mut cursor).unwrap().unwrap();
        assert!(matches!(parsed, Message::Notification(n) if n.method == "test/note"));

        let huge = b"Content-Length: 999999999\r\n\r\n";
        let mut reader = std::io::Cursor::new(huge.to_vec());
        assert!(read_message_bounded(&mut reader).is_err());

        let long_header = format!("X-Huge: {}\r\nContent-Length: 2\r\n\r\n{{}}", "x".repeat(20_000));
        let mut reader = std::io::Cursor::new(long_header.into_bytes());
        assert!(read_message_bounded(&mut reader).is_err());

        let mut empty = std::io::Cursor::new(Vec::new());
        assert!(read_message_bounded(&mut empty).unwrap().is_none());
    }

    #[test]
    fn bounded_line_reader_drains_without_unbounded_storage() {
        let data = vec![b'a'; 100_000];
        let mut cursor = std::io::Cursor::new(data);
        let mut line = Vec::new();
        let read = read_line_bounded(&mut cursor, &mut line, 16).unwrap().unwrap();
        assert!(read.truncated);
        assert_eq!(read.total, 100_000);
        assert_eq!(line.len(), 16);
    }

    #[test]
    fn command_available_finds_shells() {
        assert!(command_available("sh"));
        assert!(!command_available("definitely-not-a-real-binary-xyz"));
    }
}
