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
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::model::document::Position;

pub type LspCallback = Arc<dyn Fn(LspEvent) + Send + Sync>;

#[derive(Clone, Debug)]
pub struct ServerSpec {
    /// LSP languageId (rust, c, cpp, go, typescript, python, ...).
    pub language_id: String,
    pub command: Vec<String>,
    pub root: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LspRequestTag {
    Completion { path: PathBuf, pos: Position },
    Hover { path: PathBuf, pos: Position },
    Definition { path: PathBuf, pos: Position },
    Formatting { path: PathBuf, save_after: bool },
    DocumentSymbol { path: PathBuf },
    Rename {
        path: PathBuf,
        pos: LspPosition,
        new_name: String,
    },
    References {
        path: PathBuf,
        pos: LspPosition,
    },
    CodeAction {
        path: PathBuf,
        pos: LspPosition,
    },
    SignatureHelp {
        path: PathBuf,
        pos: LspPosition,
    },
    InlayHints {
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
    CodeLens {
        path: PathBuf,
        version: u64,
    },
    OnTypeFormatting {
        path: PathBuf,
        pos: LspPosition,
        version: u64,
    },
    FoldingRange {
        path: PathBuf,
        version: u64,
    },
    SelectionRange {
        path: PathBuf,
        pos: LspPosition,
        version: u64,
    },
    WorkspaceSymbol {
        query: String,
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
pub struct CompletionItem {
    pub label: String,
    pub detail: String,
    pub insert_text: String,
    pub filter_text: String,
    pub kind: Option<u32>,
    pub documentation: String,
    pub text_edit: Option<(LspRange, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspLocation {
    pub path: PathBuf,
    pub range: LspRange,
}

/// Parsed `WorkspaceEdit`: edits grouped by target file, first-seen order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceEdit {
    pub files: Vec<(PathBuf, Vec<TextEdit>)>,
}

impl WorkspaceEdit {
    pub fn edit_count(&self) -> usize {
        self.files.iter().map(|(_, edits)| edits.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.edit_count() == 0
    }
}

/// Parse a `WorkspaceEdit`, accepting both `changes` (URI map) and
/// `documentChanges` (`TextDocumentEdit[]`); resource operations are skipped.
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

    if let Some(changes) = result.get("changes").and_then(|v| v.as_object()) {
        for (uri, raw) in changes {
            add_edits(&mut out, uri, raw);
        }
    }
    if let Some(doc_changes) = result.get("documentChanges").and_then(|v| v.as_array()) {
        for change in doc_changes {
            let Some(uri) = change
                .pointer("/textDocument/uri")
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            if let Some(raw) = change.get("edits") {
                add_edits(&mut out, uri, raw);
            }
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
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    Some(PathBuf::from(percent_decode(rest)))
}

// ==========================================================================
// Framing

fn read_frame(reader: &mut impl BufRead) -> std::io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse::<usize>().ok();
            }
        }
    }
    let Some(len) = content_length else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing Content-Length",
        ));
    };
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let value: Value = serde_json::from_slice(&body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(value))
}

fn write_frame(writer: &mut impl Write, msg: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(msg)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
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
    let raw_items: Vec<&Value> = if let Some(items) = result.get("items").and_then(|v| v.as_array()) {
        items.iter().collect()
    } else if let Some(items) = result.as_array() {
        items.iter().collect()
    } else {
        return Vec::new();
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
        out.push(CompletionItem {
            label: label.to_string(),
            detail,
            insert_text,
            filter_text,
            kind,
            documentation,
            text_edit,
        });
    }
    out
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignatureParameter {
    /// Parameter label text (substring of the signature when the provider
    /// returned a `[start, end]` tuple).
    pub label: String,
    /// Character range of the label inside the signature label, when known.
    pub label_range: Option<(usize, usize)>,
    pub documentation: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignatureInfo {
    pub label: String,
    pub documentation: String,
    pub parameters: Vec<SignatureParameter>,
    pub active_parameter: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignatureHelp {
    pub signatures: Vec<SignatureInfo>,
    pub active_signature: u32,
    pub active_parameter: u32,
}

fn markup_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Object(map) => map
            .get("value")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        Value::Array(list) => list
            .iter()
            .map(markup_text)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub fn parse_signature_help(result: &Value) -> Option<SignatureHelp> {
    let raw_signatures = result.get("signatures")?.as_array()?;
    let mut signatures = Vec::new();
    for raw in raw_signatures {
        let label = raw
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let documentation = raw
            .get("documentation")
            .map(markup_text)
            .unwrap_or_default();
        let mut parameters = Vec::new();
        if let Some(raw_params) = raw.get("parameters").and_then(|v| v.as_array()) {
            for param in raw_params {
                let (param_label, label_range) = match param.get("label") {
                    Some(Value::String(s)) => (s.clone(), None),
                    Some(Value::Array(pair)) if pair.len() == 2 => {
                        let start = pair[0].as_u64().unwrap_or(0) as u32;
                        let end = pair[1].as_u64().unwrap_or(0) as u32;
                        let sc = crate::model::document::char_col_from_utf16(&label, start);
                        let ec = crate::model::document::char_col_from_utf16(&label, end);
                        let text: String = label
                            .chars()
                            .skip(sc)
                            .take(ec.saturating_sub(sc))
                            .collect();
                        (text, Some((sc, ec)))
                    }
                    _ => (String::new(), None),
                };
                let parameter_doc = param
                    .get("documentation")
                    .map(markup_text)
                    .unwrap_or_default();
                parameters.push(SignatureParameter {
                    label: param_label,
                    label_range,
                    documentation: parameter_doc,
                });
            }
        }
        let active_parameter = raw
            .get("activeParameter")
            .and_then(|v| v.as_i64())
            .filter(|v| *v >= 0)
            .map(|v| v as u32);
        signatures.push(SignatureInfo {
            label,
            documentation,
            parameters,
            active_parameter,
        });
    }
    if signatures.is_empty() {
        return None;
    }
    let index = |key: &str| {
        result
            .get(key)
            .and_then(|v| v.as_i64())
            .filter(|v| *v >= 0)
            .map(|v| v as u32)
            .unwrap_or(0)
    };
    Some(SignatureHelp {
        signatures,
        active_signature: index("activeSignature"),
        active_parameter: index("activeParameter"),
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LspCommand {
    pub title: String,
    pub command: String,
    pub arguments: Vec<Value>,
}

fn parse_command_link(value: &Value) -> Option<LspCommand> {
    let obj = value.as_object()?;
    let command = obj.get("command")?.as_str()?.to_string();
    if command.is_empty() {
        return None;
    }
    let title = obj
        .get("title")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&command)
        .to_string();
    let arguments = obj
        .get("arguments")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Some(LspCommand {
        title,
        command,
        arguments,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct InlayHint {
    pub position: LspPosition,
    pub label: String,
    pub kind: Option<u32>,
    pub tooltip: String,
    pub padding_left: bool,
    pub padding_right: bool,
    pub command: Option<LspCommand>,
}

fn inlay_label_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Object(map) => map
            .get("value")
            .map(|v| v.as_str().unwrap_or("").to_string())
            .unwrap_or_default(),
        Value::Array(list) => list
            .iter()
            .map(|part| match part {
                Value::String(s) => s.clone(),
                Value::Object(map) => map
                    .get("value")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

pub fn parse_inlay_hints(result: &Value) -> Vec<InlayHint> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let position =
                serde_json::from_value::<LspPosition>(item.get("position")?.clone()).ok()?;
            let label = inlay_label_text(item.get("label").unwrap_or(&Value::Null));
            if label.is_empty() {
                return None;
            }
            let kind = item
                .get("kind")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            let tooltip = item
                .get("tooltip")
                .map(markup_text)
                .unwrap_or_default();
            Some(InlayHint {
                position,
                label,
                kind,
                tooltip,
                padding_left: item
                    .get("paddingLeft")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                padding_right: item
                    .get("paddingRight")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                command: item.get("command").and_then(parse_command_link),
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct CodeLens {
    pub range: LspRange,
    pub command: Option<LspCommand>,
}

pub fn parse_code_lenses(result: &Value) -> Vec<CodeLens> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let range = serde_json::from_value::<LspRange>(item.get("range")?.clone()).ok()?;
            let command = item.get("command").and_then(parse_command_link);
            Some(CodeLens { range, command })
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
                .map(markup_text)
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoldingRange {
    pub start_line: usize,
    pub end_line: usize,
    pub kind: Option<String>,
}

pub fn parse_folding_ranges(result: &Value) -> Vec<FoldingRange> {
    let Some(items) = result.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let start = item.get("startLine")?.as_u64()? as usize;
            let end = item.get("endLine")?.as_u64()? as usize;
            if end <= start {
                return None;
            }
            let kind = item
                .get("kind")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            Some(FoldingRange {
                start_line: start,
                end_line: end,
                kind,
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

// ==========================================================================
// Client

const INIT_ID: i64 = 1;

struct Shared {
    tx: Mutex<Sender<Value>>,
    initialized: AtomicBool,
    pending: Mutex<Vec<Value>>,
    next_id: AtomicI64,
    tags: Mutex<HashMap<i64, LspRequestTag>>,
    child: Mutex<Option<Child>>,
    closed: AtomicBool,
}

impl Shared {
    fn send_raw(&self, msg: Value) -> bool {
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        tx.send(msg).is_ok()
    }

    fn send_or_queue(&self, msg: Value) {
        if self.initialized.load(Ordering::SeqCst) {
            self.send_raw(msg);
        } else {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(msg);
        }
    }

    fn flush_after_initialized(&self) {
        self.initialized.store(true, Ordering::SeqCst);
        self.send_raw(json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": {}
        }));
        let queued: Vec<Value> = {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for msg in queued {
            self.send_raw(msg);
        }
    }

    fn stop(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            let _ = child.kill();
            let _ = child.wait();
        }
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
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let stderr = child.stderr.take();
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        let shared = Arc::new(Shared {
            tx: Mutex::new(tx),
            initialized: AtomicBool::new(false),
            pending: Mutex::new(Vec::new()),
            next_id: AtomicI64::new(2),
            tags: Mutex::new(HashMap::new()),
            child: Mutex::new(Some(child)),
            closed: AtomicBool::new(false),
        });

        // Writer thread: the only owner of stdin.
        {
            let mut stdin = stdin;
            let shared_writer = shared.clone();
            let _ = thread::Builder::new()
                .name("bucode-lsp-writer".into())
                .spawn(move || {
                    while let Ok(msg) = rx.recv() {
                        if write_frame(&mut stdin, &msg).is_err() {
                            break;
                        }
                    }
                    let _ = stdin.flush();
                    let _ = &shared_writer;
                });
        }

        // Stderr thread: forward server logs.
        if let Some(stderr) = stderr {
            let callback = on_event.clone();
            let label = spec.language_id.clone();
            let _ = thread::Builder::new()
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
                });
        }

        // Reader thread: parse frames, dispatch events, answer server requests.
        {
            let shared_reader = shared.clone();
            let callback = on_event;
            let _ = thread::Builder::new()
                .name("bucode-lsp-reader".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    loop {
                        match read_frame(&mut reader) {
                            Ok(Some(msg)) => handle_incoming(&shared_reader, &msg, &callback),
                            Ok(None) => break,
                            Err(_) => break,
                        }
                    }
                    shared_reader.closed.store(true, Ordering::SeqCst);
                    let code = shared_reader
                        .child
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_mut()
                        .and_then(|c| c.try_wait().ok().flatten())
                        .and_then(|s| s.code());
                    callback(LspEvent::Exited { code });
                });
        }

        // Kill the child if the UI side drops without shutdown.
        let client = LspClient { shared };
        let params = initialize_params(spec);
        let init_msg = json!({
            "jsonrpc": "2.0",
            "id": INIT_ID,
            "method": "initialize",
            "params": params,
        });
        client.shared.send_raw(init_msg);
        Ok(client)
    }

    pub fn is_initialized(&self) -> bool {
        self.shared.initialized.load(Ordering::SeqCst)
    }

    /// Send a request; `tag` is returned with the matching `Response` event.
    pub fn request(&self, method: &str, params: Value, tag: LspRequestTag) -> i64 {
        let id = self.shared.next_id.fetch_add(1, Ordering::SeqCst);
        self.shared
            .tags
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tag);
        self.shared.send_or_queue(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        id
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.shared.send_or_queue(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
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

fn handle_incoming(shared: &Arc<Shared>, msg: &Value, callback: &LspCallback) {
    let method = msg.get("method").and_then(|m| m.as_str());
    let id = msg.get("id").cloned();
    match (method, id) {
        (Some(method), Some(id)) => {
            // Server -> client request: answer with the least surprising default.
            let result = match method {
                "workspace/configuration" => {
                    let n = msg
                        .pointer("/params/items")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0);
                    Value::Array(vec![Value::Null; n])
                }
                "workspace/applyEdit" => json!({ "applied": false }),
                "workspace/workspaceFolders" => Value::Null,
                _ => Value::Null,
            };
            shared.send_raw(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        }
        (Some(method), None) => match method {
            "textDocument/publishDiagnostics" => {
                if let Some(params) = msg.get("params") {
                    if let Some((path, diagnostics)) = parse_diagnostics(params) {
                        callback(LspEvent::Diagnostics { path, diagnostics });
                    }
                }
            }
            "window/logMessage" | "window/showMessage" => {
                let level = msg
                    .pointer("/params/type")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(3);
                let message = msg
                    .pointer("/params/message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !message.is_empty() {
                    callback(LspEvent::Log { level, message });
                }
            }
            _ => {}
        },
        (None, Some(id)) => {
            let Some(id_num) = id.as_i64() else {
                return;
            };
            if id_num == INIT_ID {
                if let Some(error) = msg.get("error") {
                    let text = format!(
                        "initialize failed: {}",
                        error
                            .get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("unknown error")
                    );
                    callback(LspEvent::Failed { error: text });
                } else {
                    shared.flush_after_initialized();
                    callback(LspEvent::Initialized);
                }
                return;
            }
            let tag = shared
                .tags
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id_num);
            if let Some(tag) = tag {
                let result = if let Some(error) = msg.get("error") {
                    let text = error
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("request failed")
                        .to_string();
                    Err(text)
                } else {
                    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                };
                callback(LspEvent::Response { tag, result });
            }
        }
        (None, None) => {}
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
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"x": "é"}});
        write_frame(&mut buf, &msg).unwrap();
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("Content-Length: "));
        assert!(text.contains("\r\n\r\n"));
        let mut cursor = Cursor::new(buf);
        let back = read_frame(&mut cursor).unwrap().unwrap();
        assert_eq!(back, msg);
        assert!(read_frame(&mut cursor).unwrap().is_none());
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
    fn parses_extended_language_feature_results() {
        let highlights = parse_document_highlights(&json!([
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 5}}, "kind": 3},
            {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}}}
        ]));
        assert_eq!(highlights.len(), 2);
        assert_eq!(highlights[0].kind, 3);
        assert_eq!(highlights[1].kind, 1);

        let sig = parse_signature_help(&json!({
            "signatures": [
                {
                    "label": "fn(a, b)",
                    "documentation": {"kind": "markdown", "value": "sig doc"},
                    "parameters": [
                        {"label": "a", "documentation": "first"},
                        {"label": [6, 7], "documentation": {"kind": "markdown", "value": "second"}}
                    ],
                    "activeParameter": 1
                }
            ],
            "activeSignature": 0,
            "activeParameter": 1
        }))
        .unwrap();
        assert_eq!(sig.active_signature, 0);
        assert_eq!(sig.active_parameter, 1);
        assert_eq!(sig.signatures[0].label, "fn(a, b)");
        assert_eq!(sig.signatures[0].documentation, "sig doc");
        assert_eq!(sig.signatures[0].parameters[0].label, "a");
        assert_eq!(sig.signatures[0].parameters[0].documentation, "first");
        assert_eq!(sig.signatures[0].parameters[1].label, "b");
        assert_eq!(sig.signatures[0].parameters[1].label_range, Some((6, 7)));
        assert_eq!(sig.signatures[0].active_parameter, Some(1));
        assert!(parse_signature_help(&json!({"signatures": []})).is_none());

        let hints = parse_inlay_hints(&json!([
            {
                "position": {"line": 0, "character": 5},
                "label": ": string",
                "kind": 1,
                "tooltip": "tip",
                "paddingLeft": true,
                "command": {"title": "Edit", "command": "sample.edit", "arguments": ["x"]}
            }
        ]));
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].position, LspPosition { line: 0, character: 5 });
        assert_eq!(hints[0].label, ": string");
        assert_eq!(hints[0].kind, Some(1));
        assert!(hints[0].padding_left);
        assert_eq!(hints[0].command.as_ref().unwrap().command, "sample.edit");

        let lenses = parse_code_lenses(&json!([
            {
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 5}},
                "command": {"title": "Run", "command": "sample.run", "arguments": [7]}
            }
        ]));
        assert_eq!(lenses.len(), 1);
        let cmd = lenses[0].command.as_ref().unwrap();
        assert_eq!(cmd.title, "Run");
        assert_eq!(cmd.command, "sample.run");
        assert_eq!(cmd.arguments, vec![json!(7)]);

        let links = parse_document_links(&json!([
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 2}}, "target": "file:///tmp/link.rs", "tooltip": "open link"}
        ]));
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].path, Some(PathBuf::from("/tmp/link.rs")));
        assert_eq!(links[0].tooltip, "open link");

        let folds = parse_folding_ranges(&json!([
            {"startLine": 0, "endLine": 2, "kind": "region"},
            {"startLine": 3, "endLine": 3}
        ]));
        assert_eq!(folds.len(), 1);
        assert_eq!(folds[0].start_line, 0);
        assert_eq!(folds[0].end_line, 2);
        assert_eq!(folds[0].kind.as_deref(), Some("region"));

        let chains = parse_selection_ranges(&json!([
            {
                "range": {"start": {"line": 0, "character": 1}, "end": {"line": 0, "character": 3}},
                "parent": {
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}},
                    "parent": {
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 0}}
                    }
                }
            }
        ]));
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0].len(), 3);
        assert_eq!(chains[0][0].start.character, 1);
        assert_eq!(chains[0][2].end.line, 1);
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
    fn parses_color_informations_and_presentations() {
        let infos = parse_color_informations(&json!([
            {
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}},
                "color": {"red": 1.0, "green": 0.5, "blue": 0.0, "alpha": 1.0}
            },
            {"range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 3}}},
            "bad"
        ]));
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].range.start, LspPosition { line: 0, character: 0 });
        assert_eq!(infos[0].range.end, LspPosition { line: 0, character: 4 });
        assert!((infos[0].color.red - 1.0).abs() < f32::EPSILON);
        assert!((infos[0].color.green - 0.5).abs() < f32::EPSILON);
        assert!((infos[0].color.blue).abs() < f32::EPSILON);
        assert!((infos[0].color.alpha - 1.0).abs() < f32::EPSILON);

        let presentations = parse_color_presentations(&json!([
            {
                "label": "rgb",
                "textEdit": {
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 4}},
                    "newText": "red"
                },
                "additionalTextEdits": [{
                    "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 1}},
                    "newText": ""
                }]
            },
            {"label": "hex"},
            {"notLabel": 1}
        ]));
        assert_eq!(presentations.len(), 2);
        assert_eq!(presentations[0].label, "rgb");
        let edit = presentations[0].text_edit.as_ref().unwrap();
        assert_eq!(edit.new_text, "red");
        assert_eq!(edit.range.start, LspPosition { line: 0, character: 0 });
        assert_eq!(presentations[0].additional_text_edits.len(), 1);
        assert_eq!(presentations[1].label, "hex");
        assert!(presentations[1].text_edit.is_none());
        assert!(parse_color_informations(&json!(null)).is_empty());
        assert!(parse_color_presentations(&json!(null)).is_empty());
    }

    #[test]
    fn command_available_finds_shells() {
        assert!(command_available("sh"));
        assert!(!command_available("definitely-not-a-real-binary-xyz"));
    }
}
