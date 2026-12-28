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
}

impl Default for ProviderCapability {
    fn default() -> Self {
        Self {
            enabled: true,
            trigger_characters: Vec::new(),
            resolve: false,
        }
    }
}

/// Parsed subset of LSP `ServerCapabilities`.
///
/// Capability gating is deliberately permissive: a missing or `null` key
/// leaves the corresponding feature enabled, and only an explicit `false`
/// (or an explicit `null`/`false` inside `textDocumentSync`) disables it.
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
    pub execute_command: bool,
    pub document_highlight: bool,
    pub document_link: bool,
    pub document_color: bool,
    pub selection_range: bool,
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
            execute_command: true,
            document_highlight: true,
            document_link: true,
            document_color: true,
            selection_range: true,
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

fn provider_capability(caps: &serde_json::Map<String, Value>, key: &str) -> ProviderCapability {
    if !capability_key_enabled(caps, key) {
        return ProviderCapability {
            enabled: false,
            ..ProviderCapability::default()
        };
    }
    let Some(Value::Object(obj)) = caps.get(key) else {
        return ProviderCapability::default();
    };
    let mut trigger_characters = Vec::new();
    if let Some(list) = obj.get("triggerCharacters").and_then(Value::as_array) {
        for item in list {
            if let Some(text) = item.as_str() {
                if !text.is_empty() {
                    trigger_characters.push(text.to_string());
                }
            }
        }
    }
    if let Some(first) = obj.get("firstTriggerCharacter").and_then(Value::as_str) {
        if !first.is_empty() && !trigger_characters.iter().any(|c| c == first) {
            trigger_characters.push(first.to_string());
        }
    }
    if let Some(list) = obj.get("moreTriggerCharacter").and_then(Value::as_array) {
        for item in list {
            if let Some(text) = item.as_str() {
                if !text.is_empty() && !trigger_characters.iter().any(|c| c == text) {
                    trigger_characters.push(text.to_string());
                }
            }
        }
    }
    let resolve = obj
        .get("resolveProvider")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    ProviderCapability {
        enabled: true,
        trigger_characters,
        resolve,
    }
}

fn sync_kind_from_value(value: Option<&Value>) -> TextDocumentSyncKind {
    match value.and_then(Value::as_i64) {
        Some(0) => TextDocumentSyncKind::None,
        Some(1) => TextDocumentSyncKind::Full,
        _ => TextDocumentSyncKind::Incremental,
    }
}

impl ServerCapabilities {
    pub fn parse(caps: Option<&Value>) -> Self {
        let mut out = Self::default();
        let Some(Value::Object(caps)) = caps else {
            return out;
        };
        if let Some(sync) = caps.get("textDocumentSync") {
            match sync {
                Value::Null => {}
                Value::Number(_) => {
                    out.sync_kind = sync_kind_from_value(Some(sync));
                    out.open_close = true;
                    out.save = true;
                }
                Value::Object(opts) => {
                    if opts.contains_key("change") {
                        out.sync_kind = sync_kind_from_value(opts.get("change"));
                    } else {
                        out.sync_kind = TextDocumentSyncKind::Incremental;
                    }
                    if let Some(open_close) = opts.get("openClose") {
                        out.open_close = open_close.as_bool().unwrap_or(false);
                    }
                    match opts.get("save") {
                        None => out.save = true,
                        Some(Value::Bool(enabled)) => out.save = *enabled,
                        Some(Value::Object(save_opts)) => {
                            out.save = true;
                            out.save_include_text = save_opts
                                .get("includeText")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                        }
                        Some(Value::Null) => out.save = false,
                        Some(_) => out.save = true,
                    }
                }
                _ => {}
            }
        }
        out.completion = provider_capability(caps, "completionProvider");
        out.signature_help = provider_capability(caps, "signatureHelpProvider");
        out.on_type_formatting = provider_capability(caps, "onTypeFormattingProvider");
        out.hover = capability_key_enabled(caps, "hoverProvider");
        out.definition = capability_key_enabled(caps, "definitionProvider");
        out.references = capability_key_enabled(caps, "referencesProvider");
        out.document_symbol = capability_key_enabled(caps, "documentSymbolProvider");
        out.workspace_symbol = capability_key_enabled(caps, "workspaceSymbolProvider");
        out.formatting = capability_key_enabled(caps, "documentFormattingProvider");
        out.range_formatting = capability_key_enabled(caps, "documentRangeFormattingProvider");
        out.rename = capability_key_enabled(caps, "renameProvider");
        out.code_action = capability_key_enabled(caps, "codeActionProvider");
        out.execute_command = capability_key_enabled(caps, "executeCommandProvider");
        out.document_highlight = capability_key_enabled(caps, "documentHighlightProvider");
        out.document_link = capability_key_enabled(caps, "documentLinkProvider");
        out.document_color = capability_key_enabled(caps, "colorProvider");
        out.selection_range = capability_key_enabled(caps, "selectionRangeProvider");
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
    WorkspaceSymbol {
        query: String,
        generation: u64,
    },
    DocumentColor {
        path: PathBuf,
        version: u64,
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
    Exited { code: Option<i32> },
}

// ==========================================================================
// Protocol types

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct Diagnostic {
    pub range: LspRange,
    #[serde(default)]
    pub severity: Option<u8>,
    #[serde(default)]
    pub code: Option<Value>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub tags: Option<Vec<u8>>,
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
        let mut obj = serde_json::Map::new();
        obj.insert(
            "range".into(),
            serde_json::to_value(self.range).unwrap_or(Value::Null),
        );
        obj.insert("message".into(), Value::String(self.message.clone()));
        if let Some(severity) = self.severity {
            obj.insert("severity".into(), json!(severity));
        }
        if let Some(code) = &self.code {
            obj.insert("code".into(), code.clone());
        }
        if let Some(source) = &self.source {
            obj.insert("source".into(), Value::String(source.clone()));
        }
        if let Some(tags) = &self.tags {
            obj.insert("tags".into(), json!(tags));
        }
        Value::Object(obj)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TextEdit {
    pub range: LspRange,
    #[serde(rename = "newText")]
    pub new_text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionCommand {
    pub title: String,
    pub command: String,
    pub arguments: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletionItem {
    pub label: String,
    pub detail: String,
    pub insert_text: String,
    pub filter_text: String,
    pub kind: Option<u32>,
    pub documentation: String,
    pub text_edit: Option<(LspRange, String)>,
    pub additional_text_edits: Vec<TextEdit>,
    pub command: Option<CompletionCommand>,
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

/// Parse a `WorkspaceEdit`, accepting `changes` (URI map) and
/// `documentChanges` (`TextDocumentEdit[]` plus resource operations). When a
/// `documentChanges` array is present it is authoritative and `changes` is
/// ignored, matching the protocol.
pub fn parse_workspace_edit(result: &Value) -> WorkspaceEdit {
    let mut out = WorkspaceEdit::default();

    fn add_edits(out: &mut WorkspaceEdit, uri: &str, raw: &Value) {
        let Some(path) = path_from_uri(uri) else {
            return;
        };
        let Some(list) = raw.as_array() else {
            return;
        };
        let edits: Vec<TextEdit> = list
            .iter()
            .filter_map(|v| serde_json::from_value::<TextEdit>(v.clone()).ok())
            .collect();
        if edits.is_empty() {
            return;
        }
        if let Some((_, existing)) = out.files.iter_mut().find(|(p, _)| p == &path) {
            existing.extend(edits);
        } else {
            out.files.push((path, edits));
        }
    }

    fn parse_resource_op(change: &Value) -> Option<ResourceOperation> {
        let kind = match change.get("kind").and_then(Value::as_str)? {
            "create" => ResourceOperationKind::Create,
            "rename" => ResourceOperationKind::Rename,
            "delete" => ResourceOperationKind::Delete,
            _ => return None,
        };
        let options = change.get("options");
        let flag = |key: &str| {
            options
                .and_then(|o| o.get(key))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        match kind {
            ResourceOperationKind::Create => {
                let path = path_from_uri(change.get("uri")?.as_str()?)?;
                Some(ResourceOperation {
                    kind,
                    path,
                    new_path: None,
                    overwrite: flag("overwrite"),
                    ignore_if_exists: flag("ignoreIfExists"),
                    ignore_if_not_exists: false,
                    recursive: false,
                })
            }
            ResourceOperationKind::Rename => {
                let path = path_from_uri(change.get("oldUri")?.as_str()?)?;
                let new_path = path_from_uri(change.get("newUri")?.as_str()?)?;
                Some(ResourceOperation {
                    kind,
                    path,
                    new_path: Some(new_path),
                    overwrite: flag("overwrite"),
                    ignore_if_exists: flag("ignoreIfExists"),
                    ignore_if_not_exists: false,
                    recursive: false,
                })
            }
            ResourceOperationKind::Delete => {
                let path = path_from_uri(change.get("uri")?.as_str()?)?;
                Some(ResourceOperation {
                    kind,
                    path,
                    new_path: None,
                    overwrite: false,
                    ignore_if_exists: false,
                    ignore_if_not_exists: flag("ignoreIfNotExists"),
                    recursive: flag("recursive"),
                })
            }
        }
    }

    if let Some(doc_changes) = result.get("documentChanges").and_then(|v| v.as_array()) {
        for change in doc_changes {
            if let Some(op) = parse_resource_op(change) {
                out.resource_operations.push(op);
                continue;
            }
            let Some(uri) = change
                .pointer("/textDocument/uri")
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            if let Some(version) = change
                .pointer("/textDocument/version")
                .and_then(Value::as_u64)
            {
                if let Some(path) = path_from_uri(uri) {
                    out.versions.insert(path, version);
                }
            }
            if let Some(raw) = change.get("edits") {
                add_edits(&mut out, uri, raw);
            }
        }
    } else if let Some(changes) = result.get("changes").and_then(|v| v.as_object()) {
        for (uri, raw) in changes {
            add_edits(&mut out, uri, raw);
        }
    }
    out
}

/// Parsed LSP `CodeAction` (or bare `Command` entry in the result array).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeAction {
    pub title: String,
    pub kind: Option<String>,
    pub is_preferred: bool,
    pub edit: Option<WorkspaceEdit>,
    pub command: Option<(String, Vec<Value>)>,
}

/// Parse `textDocument/codeAction` results; actions without an edit or command
/// are dropped because bucode does not resolve actions.
pub fn parse_code_actions(result: &Value) -> Vec<CodeAction> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(title) = item.get("title").and_then(|v| v.as_str()) else {
            continue;
        };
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
                let args = item
                    .get("arguments")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                Some((name.to_string(), args))
            } else {
                let name = cmd.get("command").and_then(|v| v.as_str())?.to_string();
                let args = cmd
                    .get("arguments")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                Some((name, args))
            }
        });
        if edit.is_none() && command.is_none() {
            continue;
        }
        out.push(CodeAction {
            title: title.to_string(),
            kind,
            is_preferred,
            edit,
            command,
        });
    }
    out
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

pub fn uri_from_path(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|d| d.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let abs = abs.canonicalize().unwrap_or(abs);
    let bytes = abs.to_string_lossy();
    format!("file://{}", percent_encode_path(bytes.as_bytes()))
}

fn percent_decode(text: &str) -> String {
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

pub fn path_from_uri(uri: &str) -> Option<PathBuf> {
    let (scheme, after_scheme) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let (authority, path) = if let Some(after_slashes) = after_scheme.strip_prefix("//") {
        let slash = after_slashes.find('/')?;
        (&after_slashes[..slash], &after_slashes[slash..])
    } else {
        ("", after_scheme)
    };
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let decoded = percent_decode(path);
    if decoded.is_empty() {
        return None;
    }
    Some(PathBuf::from(decoded))
}

// ==========================================================================
// Parsers

pub fn parse_diagnostics(params: &Value) -> Option<(PathBuf, Vec<Diagnostic>)> {
    let uri = params.get("uri")?.as_str()?;
    let path = path_from_uri(uri)?;
    let list = params.get("diagnostics")?.as_array()?;
    let diagnostics = list
        .iter()
        .filter_map(|v| serde_json::from_value::<Diagnostic>(v.clone()).ok())
        .collect();
    Some((path, diagnostics))
}

fn documentation_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Object(o) => o
            .get("value")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string(),
        Value::Array(items) => items
            .iter()
            .map(documentation_text)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

pub fn parse_completion(result: &Value) -> Vec<CompletionItem> {
    parse_completion_list(result).0
}

/// Parse a completion response, returning the items and whether the server
/// marked the list incomplete (the client should re-request as the user types).
pub fn parse_completion_list(result: &Value) -> (Vec<CompletionItem>, bool) {
    let (raw_items, incomplete): (Vec<&Value>, bool) =
        if let Some(items) = result.get("items").and_then(|v| v.as_array()) {
            (
                items.iter().collect(),
                result
                    .get("isIncomplete")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            )
        } else if let Some(items) = result.as_array() {
            (items.iter().collect(), false)
        } else {
            return (Vec::new(), false);
        };
    let mut out = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        let Some(label) = raw.get("label").and_then(|v| v.as_str()) else {
            continue;
        };
        let detail = raw
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let documentation = raw
            .get("documentation")
            .map(documentation_text)
            .unwrap_or_default();
        let insert_text = raw
            .get("insertText")
            .and_then(|v| v.as_str())
            .unwrap_or(label)
            .to_string();
        let filter_text = raw
            .get("filterText")
            .and_then(|v| v.as_str())
            .unwrap_or(label)
            .to_string();
        let kind = raw
            .get("kind")
            .and_then(|v| v.as_u64())
            .map(|k| k as u32);
        let text_edit = raw.get("textEdit").and_then(|te| {
            let new_text = te.get("newText")?.as_str()?.to_string();
            let range_val = te.get("range").or_else(|| te.get("insert"))?;
            let range: LspRange = serde_json::from_value(range_val.clone()).ok()?;
            Some((range, new_text))
        });
        let additional_text_edits = raw
            .get("additionalTextEdits")
            .and_then(Value::as_array)
            .map(|edits| {
                edits
                    .iter()
                    .filter_map(|v| serde_json::from_value::<TextEdit>(v.clone()).ok())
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
        out.push(CompletionItem {
            label: label.to_string(),
            detail,
            insert_text,
            filter_text,
            kind,
            documentation,
            text_edit,
            additional_text_edits,
            command,
        });
    }
    (out, incomplete)
}

pub fn parse_hover(result: &Value) -> Option<String> {
    let contents = result.get("contents")?;
    let text = documentation_text(contents);
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn utf16_slice(text: &str, start: u64, end: u64) -> String {
    if end <= start {
        return String::new();
    }
    let mut out = String::new();
    let mut unit = 0u64;
    for ch in text.chars() {
        let next = unit + ch.len_utf16() as u64;
        if unit >= start && next <= end {
            out.push(ch);
        }
        unit = next;
        if unit >= end {
            break;
        }
    }
    out
}

/// Parse `textDocument/signatureHelp` responses or normalized signature help
/// returned by extension providers.
pub fn parse_signature_help(result: &Value) -> Option<SignatureHelpData> {
    let items = result.get("signatures")?.as_array()?;
    let mut signatures = Vec::with_capacity(items.len());
    for item in items {
        let label = item
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if label.is_empty() {
            continue;
        }
        let documentation = item
            .get("documentation")
            .map(documentation_text)
            .unwrap_or_default();
        let mut parameters = Vec::new();
        if let Some(list) = item.get("parameters").and_then(Value::as_array) {
            for param in list {
                let raw_label = param.get("label").unwrap_or(&Value::Null);
                let (label_text, label_range) = match raw_label {
                    Value::String(text) => (text.clone(), None),
                    Value::Array(pair) if pair.len() >= 2 => {
                        let start = pair[0].as_u64().unwrap_or(0);
                        let end = pair[1].as_u64().unwrap_or(0);
                        let sc = char_col_from_utf16(&label, start as u32);
                        let ec = char_col_from_utf16(&label, end as u32);
                        let text: String = label.chars().skip(sc).take(ec.saturating_sub(sc)).collect();
                        (text, Some((sc, ec)))
                    }
                    _ => (raw_label.as_str().unwrap_or("").to_string(), None),
                };
                let documentation = param
                    .get("documentation")
                    .map(documentation_text)
                    .unwrap_or_default();
                parameters.push(SignatureParameter {
                    label: label_text,
                    label_range,
                    documentation,
                });
            }
        }
        let active_parameter = item
            .get("activeParameter")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        signatures.push(SignatureInformation {
            label,
            documentation,
            parameters,
            active_parameter,
        });
    }
    if signatures.is_empty() {
        return None;
    }
    let active_signature = result
        .get("activeSignature")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let active_signature = active_signature.min(signatures.len() - 1);
    let active_parameter = result
        .get("activeParameter")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    Some(SignatureHelpData {
        signatures,
        active_signature,
        active_parameter,
    })
}

pub fn parse_locations(result: &Value) -> Vec<LspLocation> {
    fn one(v: &Value) -> Option<LspLocation> {
        let uri = v
            .get("uri")
            .or_else(|| v.get("targetUri"))
            .and_then(|u| u.as_str())?;
        let range_val = v
            .get("range")
            .or_else(|| v.get("targetSelectionRange"))
            .or_else(|| v.get("targetRange"))?;
        let range: LspRange = serde_json::from_value(range_val.clone()).ok()?;
        Some(LspLocation {
            path: path_from_uri(uri)?,
            range,
        })
    }
    match result {
        Value::Array(items) => items.iter().filter_map(one).collect(),
        Value::Object(_) => one(result).into_iter().collect(),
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

/// Parse `textDocument/documentSymbol` results: hierarchical `DocumentSymbol[]`
/// (which use `default_uri` for the file) or flat `SymbolInformation[]`.
pub fn parse_symbols(result: &Value, default_uri: Option<&str>) -> Vec<SymbolItem> {
    let mut out: Vec<SymbolItem> = Vec::new();
    let Some(items) = result.as_array() else {
        return out;
    };
    fn flatten(
        value: &Value,
        uri_hint: Option<&str>,
        container: Option<&str>,
        out: &mut Vec<SymbolItem>,
    ) {
        let Some(name) = value.get("name").and_then(|v| v.as_str()) else {
            return;
        };
        let kind = value.get("kind").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let location = value.get("location");
        let uri = location
            .and_then(|l| l.get("uri"))
            .and_then(|u| u.as_str())
            .or(uri_hint);
        let range_val = value.get("range").or_else(|| location.and_then(|l| l.get("range")));
        let selection_val = value.get("selectionRange").or(range_val.clone());
        if let (Some(uri), Some(range_val)) = (uri, range_val) {
            if let Some(path) = path_from_uri(uri) {
                if let Ok(range) = serde_json::from_value::<LspRange>(range_val.clone()) {
                    let selection = selection_val
                        .and_then(|v| serde_json::from_value::<LspRange>(v.clone()).ok())
                        .unwrap_or(range);
                    let detail = value
                        .get("containerName")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or_else(|| container.map(|c| c.to_string()))
                        .unwrap_or_else(|| symbol_kind_label(kind).to_string());
                    out.push(SymbolItem {
                        name: name.to_string(),
                        detail,
                        kind,
                        path,
                        range,
                        selection,
                    });
                }
            }
        }
        if let Some(children) = value.get("children").and_then(|c| c.as_array()) {
            for child in children {
                flatten(child, uri, Some(name), out);
            }
        }
    }
    for item in items {
        flatten(item, default_uri, None, &mut out);
    }
    out
}

pub fn parse_text_edits(result: &Value) -> Vec<TextEdit> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| serde_json::from_value::<TextEdit>(v.clone()).ok())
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
            let range = serde_json::from_value::<LspRange>(item.get("range")?.clone()).ok()?;
            let kind = item.get("kind").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as u32;
            Some(DocumentHighlight { range, kind })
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
            let range = serde_json::from_value::<LspRange>(item.get("range")?.clone()).ok()?;
            let target = item
                .get("target")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let path = target.as_deref().and_then(path_from_uri);
            let tooltip = item
                .get("tooltip")
                .map(documentation_text)
                .unwrap_or_default();
            Some(DocumentLink {
                range,
                target,
                path,
                tooltip,
            })
        })
        .collect()
}

/// Parse `textDocument/selectionRange` results into per-position chains,
/// innermost range first, outermost range last.
pub fn parse_selection_ranges(result: &Value) -> Vec<Vec<LspRange>> {
    fn collect(node: &Value, chain: &mut Vec<LspRange>) {
        let Some(range_val) = node.get("range") else {
            return;
        };
        let Ok(range) = serde_json::from_value::<LspRange>(range_val.clone()) else {
            return;
        };
        chain.push(range);
        if let Some(parent) = node.get("parent") {
            collect(parent, chain);
        }
    }
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .map(|item| {
            let mut chain = Vec::new();
            collect(item, &mut chain);
            chain
        })
        .filter(|chain| !chain.is_empty())
        .collect()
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
            let range = serde_json::from_value::<LspRange>(item.get("range")?.clone()).ok()?;
            let color = item.get("color")?.as_object()?;
            let channel = |key: &str, default: f32| {
                color
                    .get(key)
                    .and_then(|v| v.as_f64())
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
                .and_then(|v| serde_json::from_value::<TextEdit>(v.clone()).ok());
            let additional_text_edits = item
                .get("additionalTextEdits")
                .and_then(|v| v.as_array())
                .map(|edits| {
                    edits
                        .iter()
                        .filter_map(|v| serde_json::from_value::<TextEdit>(v.clone()).ok())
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

/// Parse extension-provided folding ranges (`{start, end}` 0-based lines) into
/// sorted, de-duplicated inclusive line ranges clipped to the document.
pub fn parse_folding_ranges(result: &Value, line_count: usize) -> Vec<(usize, usize)> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    if line_count == 0 {
        return Vec::new();
    }
    let last_line = line_count - 1;
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for item in items {
        let start = item
            .get("start")
            .and_then(Value::as_i64)
            .or_else(|| item.get("startLine").and_then(Value::as_i64));
        let end = item
            .get("end")
            .and_then(Value::as_i64)
            .or_else(|| item.get("endLine").and_then(Value::as_i64));
        let (Some(start), Some(end)) = (start, end) else {
            continue;
        };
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

struct Shared {
    tx: Mutex<Option<Sender<Message>>>,
    initialized: AtomicBool,
    pending: Mutex<Vec<Message>>,
    next_id: AtomicI64,
    tags: Mutex<HashMap<RequestId, LspRequestTag>>,
    child: Mutex<Option<Child>>,
    closed: AtomicBool,
    capabilities: Mutex<ServerCapabilities>,
    workspace_folders: Option<Value>,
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
            json!({}),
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
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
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
        let workspace_folders = params
            .get("workspaceFolders")
            .filter(|v| !v.is_null())
            .cloned();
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
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok).take(4000) {
                        if line.trim().is_empty() {
                            continue;
                        }
                        callback(LspEvent::Log {
                            level: 3,
                            message: format!("[{label}] {line}"),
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
                        match Message::read(&mut reader) {
                            Ok(Some(msg)) => {
                                let Some(shared) = weak.upgrade() else {
                                    return;
                                };
                                handle_incoming(&shared, &msg, &callback);
                            }
                            Ok(None) => break,
                            Err(error) => {
                                if weak.upgrade().is_some() {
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

fn initialize_params(spec: &ServerSpec) -> Value {
    let root = spec.root.as_ref().filter(|r| r.is_dir()).cloned();
    let root_uri = root.as_ref().map(|r| uri_from_path(r));
    let root_path = root.as_ref().map(|r| r.to_string_lossy().into_owned());
    let folders = root
        .as_ref()
        .map(|r| {
            vec![json!({
                "uri": uri_from_path(r),
                "name": r.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "workspace".into()),
            })]
        })
        .unwrap_or_default();
    json!({
        "processId": std::process::id(),
        "clientInfo": { "name": "bucode", "version": env!("CARGO_PKG_VERSION") },
        "rootUri": root_uri,
        "rootPath": root_path,
        "workspaceFolders": if folders.is_empty() { Value::Null } else { Value::Array(folders) },
        "capabilities": {
            "workspace": {
                "configuration": true,
                "workspaceFolders": true,
                "applyEdit": false,
                "didChangeConfiguration": { "dynamicRegistration": false }
            },
            "textDocument": {
                "synchronization": {
                    "dynamicRegistration": false,
                    "willSave": false,
                    "willSaveWaitUntil": false,
                    "didSave": true
                },
                "completion": {
                    "dynamicRegistration": false,
                    "contextSupport": false,
                    "completionItem": {
                        "snippetSupport": false,
                        "documentationFormat": ["markdown", "plaintext"],
                        "insertReplaceSupport": false,
                        "resolveSupport": { "properties": [] }
                    }
                },
                "hover": {
                    "dynamicRegistration": false,
                    "contentFormat": ["markdown", "plaintext"]
                },
                "definition": { "dynamicRegistration": false, "linkSupport": false },
                "formatting": { "dynamicRegistration": false },
                "documentSymbol": {
                    "dynamicRegistration": false,
                    "hierarchicalDocumentSymbolSupport": true
                },
                "rename": { "dynamicRegistration": false, "prepareSupport": false },
                "references": { "dynamicRegistration": false },
                "codeAction": {
                    "dynamicRegistration": false,
                    "isPreferredSupport": true,
                    "codeActionLiteralSupport": {
                        "codeActionKind": {
                            "valueSet": [
                                "quickfix",
                                "refactor",
                                "refactor.extract",
                                "refactor.inline",
                                "refactor.rewrite",
                                "source"
                            ]
                        }
                    }
                },
                "publishDiagnostics": { "relatedInformation": false, "versionSupport": false }
            }
        }
    })
}

fn handle_incoming(shared: &Arc<Shared>, msg: &Message, callback: &LspCallback) {
    match msg {
        Message::Request(req) => {
            // Server -> client request: answer with the least surprising default.
            let result = match req.method.as_str() {
                "workspace/configuration" => {
                    let n = req
                        .params
                        .pointer("/items")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0);
                    Value::Array(vec![Value::Null; n])
                }
                "workspace/applyEdit" => json!({ "applied": false }),
                "workspace/workspaceFolders" => {
                    shared.workspace_folders.clone().unwrap_or(Value::Null)
                }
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
                let level = not.params.pointer("/type").and_then(|v| v.as_i64()).unwrap_or(3);
                let message = not
                    .params
                    .pointer("/message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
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
                        let capabilities =
                            ServerCapabilities::parse(result.pointer("/capabilities"));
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
        assert!(uri.starts_with("file:///"), "{uri}");
        assert!(!uri.contains(' '), "{uri}");
        let back = path_from_uri(&uri).unwrap();
        // The file does not exist so canonicalize leaves the path as-is; the
        // temp dir may be a symlink on some systems, compare file name + tail.
        assert!(back.ends_with("file name.rs"), "{back:?}");
        assert!(uri.contains("%20"), "{uri}");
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
                {"start": 1, "end": 2, "kind": "region"},
                {"start": 1, "end": 4},
                {"start": 3, "end": 3},
                {"start": 2, "end": 1},
                {"start": 20, "end": 25},
                {"start": 0, "end": 99}
            ]),
            8,
        );
        assert_eq!(ranges, vec![(0, 7), (1, 4), (5, 7)]);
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
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(std::time::Duration::from_millis(200)) {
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
    fn command_available_finds_shells() {
        assert!(command_available("sh"));
        assert!(!command_available("definitely-not-a-real-binary-xyz"));
    }
}
