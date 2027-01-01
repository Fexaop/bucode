//! Workbench side of the language server integration: server lifecycle,
//! incremental document sync, diagnostics, completion popup, hover popup and
//! the definition/formatting commands.
//!
//! LSP servers run in background threads (see `services::lsp`); their events
//! arrive on the UI thread through BUI's `UiSender` and mutate the workbench
//! from `on_lsp_event`. Rendering reads only model state.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use blenderui::prelude::*;
use serde_json::json;

use crate::model::document::{
    Position, TAB_WIDTH, TextDocument, byte_of_col, char_col_from_utf16, display_col, utf16_col,
};
use crate::model::syntax::{Language, TokenKind};
use crate::model::viewmap::WrapLayout;
use crate::services::lsp::{
    CompletionItem, Diagnostic, LspCallback, LspClient, LspEvent, LspLocation, LspPosition,
    LspRange, LspRefreshKind, LspRequestTag, MAX_COMPLETION_ITEMS, ProviderCapability,
    ResourceOperationKind, ServerSpec, SignatureHelpData, TextEdit, WorkspaceEdit,
    command_available, completion_item_to_resolve_value,
    parse_code_action, parse_code_actions,
    parse_call_hierarchy_incoming, parse_call_hierarchy_items, parse_call_hierarchy_outgoing,
    parse_color_informations, parse_color_presentations, parse_completion_item,
    parse_completion_list,
    parse_document_highlights, parse_document_links, parse_folding_ranges,
    parse_hover, parse_linked_editing_ranges, parse_locations, parse_selection_ranges,
    parse_signature_help, parse_symbols,
    parse_text_edits, parse_type_hierarchy_items, parse_type_hierarchy_subtypes,
    parse_type_hierarchy_supertypes, parse_workspace_edit, uri_from_path, HierarchyItem,
};

use super::extensions::{
    CommittedFileOp, CreateOutcome, FileOpEffect, ResolvedFileOp, VirtualFs,
    canonical_path_key, commit_file_operation, emit_extension_fs_event,
    rebase_path_through_effects, resolve_workspace_edit_path,
};
use super::{
    CodeLensSpan, CompletionState, ExtLanguagePending, HierarchyDirection, HierarchyKind,
    HierarchyPending, HierarchyStage, HierarchyState, HierarchyTrailEntry, HoverState,
    InlayHintSpan, LINE_H, SelectionChainState, SelectionDirection, SelectionPendingState,
    SemanticTokenSpan, SignatureHelpState, TEXT_PAD, Workbench,
    semantic_modifier_bit,
};

const MAX_COMPLETION_ROWS: usize = 12;
const MAX_CODE_LENSES: usize = 5000;
const MAX_CODE_LENS_RESOLVES: usize = 64;
const MAX_CODE_LENS_TITLE_BYTES: usize = 1024;
const MAX_CODE_LENS_COMMAND_BYTES: usize = 4096;
const MAX_CODE_LENS_ARGS: usize = 64;
const MAX_CODE_LENS_ARGS_BYTES: usize = 16 * 1024;
const MAX_INLAY_HINTS: usize = 10_000;
const MAX_INLAY_LABEL_BYTES: usize = 4096;
const MAX_INLAY_TOOLTIP_BYTES: usize = 16 * 1024;
const MAX_INLAY_TEXT_EDITS: usize = 64;
const MAX_INLAY_EDIT_BYTES: usize = 16 * 1024;
const HOVER_DEBOUNCE_MS: u64 = 300;
const SCROLLBAR_W: f32 = 14.0;
const MINIMAP_W: f32 = 70.0;

/// A format-on-save request waiting for its language server to start.
#[derive(Clone, Debug)]
struct PendingFormatSave {
    lang: Language,
    path: PathBuf,
    save_after: bool,
}

// Per-workbench demand queues live in thread-local maps keyed by the
// workbench address so `lsp_shutdown_all` can release them without adding
// state to `Workbench` (which is owned by the shared mod.rs). Demands are
// consumed by `ensure_lsp_services` during render; startup-opened documents
// never spawn servers on their own.
thread_local! {
    static LSP_DEMAND: RefCell<HashMap<usize, HashSet<Language>>> =
        RefCell::new(HashMap::new());
    static LSP_PENDING_FORMATS: RefCell<HashMap<usize, Vec<PendingFormatSave>>> =
        RefCell::new(HashMap::new());
    /// Generation of the active spawn/connection per language. Async events
    /// carry the generation they were spawned for so shutdown/reload and
    /// rapid re-spawns cannot interleave stale worker events with a new client.
    static LSP_SPAWN_GENERATIONS: RefCell<HashMap<usize, HashMap<Language, u64>>> =
        RefCell::new(HashMap::new());
    static LSP_SPAWN_NEXT_GENERATION: Cell<u64> = const { Cell::new(1) };
}

fn workbench_lsp_key(wb: &Workbench) -> usize {
    wb as *const Workbench as usize
}

fn queue_lsp_demand(key: usize, lang: Language) {
    if lang == Language::Plain {
        return;
    }
    LSP_DEMAND.with(|demand| {
        demand
            .borrow_mut()
            .entry(key)
            .or_default()
            .insert(lang);
    });
}

fn take_lsp_demands(key: usize) -> Vec<Language> {
    LSP_DEMAND.with(|demand| {
        demand
            .borrow_mut()
            .remove(&key)
            .map(|langs| langs.into_iter().collect())
            .unwrap_or_default()
    })
}

fn queue_pending_format(key: usize, lang: Language, path: PathBuf, save_after: bool) {
    LSP_PENDING_FORMATS.with(|pending| {
        let mut pending = pending.borrow_mut();
        let entries = pending.entry(key).or_default();
        entries.retain(|entry| {
            !(entry.lang == lang && entry.path == path && entry.save_after == save_after)
        });
        entries.push(PendingFormatSave {
            lang,
            path,
            save_after,
        });
    });
}

fn take_pending_formats(key: usize, lang: Language) -> Vec<PendingFormatSave> {
    LSP_PENDING_FORMATS.with(|pending| {
        let mut pending = pending.borrow_mut();
        let Some(entries) = pending.get_mut(&key) else {
            return Vec::new();
        };
        let mut taken = Vec::new();
        entries.retain(|entry| {
            if entry.lang == lang {
                taken.push(entry.clone());
                false
            } else {
                true
            }
        });
        if entries.is_empty() {
            pending.remove(&key);
        }
        taken
    })
}

fn clear_lsp_thread_state_for_lang(key: usize, lang: Language) {
    LSP_DEMAND.with(|demand| {
        let mut demand = demand.borrow_mut();
        let Some(langs) = demand.get_mut(&key) else {
            return;
        };
        langs.remove(&lang);
        if langs.is_empty() {
            demand.remove(&key);
        }
    });
    LSP_PENDING_FORMATS.with(|pending| {
        let mut pending = pending.borrow_mut();
        let Some(entries) = pending.get_mut(&key) else {
            return;
        };
        entries.retain(|entry| entry.lang != lang);
        if entries.is_empty() {
            pending.remove(&key);
        }
    });
    LSP_SPAWN_GENERATIONS.with(|generations| {
        let mut generations = generations.borrow_mut();
        let Some(by_lang) = generations.get_mut(&key) else {
            return;
        };
        by_lang.remove(&lang);
        if by_lang.is_empty() {
            generations.remove(&key);
        }
    });
}

fn clear_lsp_thread_state(key: usize) {
    LSP_DEMAND.with(|demand| {
        demand.borrow_mut().remove(&key);
    });
    LSP_PENDING_FORMATS.with(|pending| {
        pending.borrow_mut().remove(&key);
    });
    LSP_SPAWN_GENERATIONS.with(|generations| {
        generations.borrow_mut().remove(&key);
    });
}

fn next_spawn_generation(key: usize, lang: Language) -> u64 {
    let generation = LSP_SPAWN_NEXT_GENERATION.with(|next| {
        let value = next.get().wrapping_add(1).max(1);
        next.set(value);
        value
    });
    LSP_SPAWN_GENERATIONS.with(|generations| {
        generations
            .borrow_mut()
            .entry(key)
            .or_default()
            .insert(lang, generation);
    });
    generation
}

fn spawn_generation_matches(key: usize, lang: Language, generation: u64) -> bool {
    LSP_SPAWN_GENERATIONS.with(|generations| {
        generations
            .borrow()
            .get(&key)
            .and_then(|by_lang| by_lang.get(&lang))
            .copied()
            == Some(generation)
    })
}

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

/// Start column of the identifier prefix ending at `col`.
fn completion_prefix_start(line: &str, col: usize) -> usize {
    let mut start = 0usize;
    let mut count = 0usize;
    for (i, ch) in line.chars().enumerate() {
        if i >= col {
            break;
        }
        if !is_word_char(ch) {
            start = i + 1;
        }
        count = i + 1;
    }
    if col > count {
        count
    } else {
        start
    }
}

/// Query string to filter an auto-completion list with. Returns `None` when
/// the cursor is not after an identifier or immediately after `.`.
fn completion_prefix_query(line: &str, prefix_start: usize, cursor: usize) -> Option<String> {
    let mut prefix = String::new();
    let mut count = 0usize;
    for (i, ch) in line.chars().enumerate() {
        if i >= cursor {
            break;
        }
        if i >= prefix_start {
            if !is_word_char(ch) {
                return None;
            }
            prefix.push(ch);
        }
        count = i + 1;
    }
    if count < cursor && prefix_start < cursor {
        return None;
    }
    if !prefix.is_empty() {
        Some(prefix)
    } else if prefix_start > 0 && line.chars().nth(prefix_start - 1) == Some('.') {
        Some(String::new())
    } else {
        None
    }
}

fn auto_completion_trigger_char(c: char) -> bool {
    is_word_char(c) || c == '.'
}

/// Char count after newline normalization matching `TextDocument::apply_edit`.
fn normalized_char_len(text: &str) -> usize {
    let mut count = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' && chars.peek() == Some(&'\n') {
            chars.next();
        }
        count += 1;
    }
    count
}

/// Half-open range overlap used to drop conflicting completion
/// `additionalTextEdits`. Point ranges only conflict with another point at
/// the same offset or when strictly inside the other range.
fn ranges_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    if a_start == a_end && b_start == b_end {
        return a_start == b_start;
    }
    if a_start == a_end {
        return a_start > b_start && a_start < b_end;
    }
    if b_start == b_end {
        return b_start > a_start && b_start < a_end;
    }
    a_start < b_end && b_start < a_end
}

fn completion_response_is_stale(
    path_matches: bool,
    req_version: u64,
    cur_version: u64,
    req_pos: Position,
    cur_pos: Position,
) -> bool {
    !path_matches || req_version != cur_version || req_pos != cur_pos
}

fn signature_help_response_is_stale(
    path_matches: bool,
    req_version: u64,
    cur_version: u64,
    req_pos: Position,
    cur_pos: Position,
) -> bool {
    !path_matches || req_version != cur_version || req_pos != cur_pos
}

/// Raw character column for `target_disp` within a character span. Tabs snap
/// to the next stop when clicked in their right half. Returns `None` past the
/// end of the span (hover only targets actual characters).
fn raw_col_in_span(
    line: &str,
    start_col: usize,
    end_col: usize,
    target_disp: usize,
) -> Option<usize> {
    let mut disp = 0usize;
    for (local, ch) in line
        .chars()
        .skip(start_col)
        .take(end_col.saturating_sub(start_col))
        .enumerate()
    {
        let w = if ch == '\t' {
            TAB_WIDTH - (disp % TAB_WIDTH)
        } else {
            1
        };
        if target_disp < disp + w {
            let col = start_col + local;
            return Some(if ch == '\t' && target_disp >= disp + w / 2 {
                col + 1
            } else {
                col
            });
        }
        disp += w;
    }
    None
}

#[derive(Clone, Copy, Debug)]
struct HoverHitbox {
    vp_x: f32,
    vp_y: f32,
    vp_w: f32,
    vp_h: f32,
    gutter_w: f32,
    scroll_x: f32,
    scroll_y: f32,
    char_w: f32,
    minimap: bool,
}

impl HoverHitbox {
    fn hit_test(
        &self,
        doc: &TextDocument,
        wrap: Option<&WrapLayout>,
        x: f32,
        y: f32,
    ) -> Option<Position> {
        if ![
            self.vp_x,
            self.vp_y,
            self.vp_w,
            self.vp_h,
            self.gutter_w,
            self.scroll_x,
            self.scroll_y,
            self.char_w,
            x,
            y,
        ]
        .iter()
        .all(|v| v.is_finite())
        {
            return None;
        }
        if self.vp_w <= 0.0
            || self.vp_h <= 0.0
            || self.char_w <= 0.0
            || self.gutter_w < 0.0
            || self.scroll_x < 0.0
            || self.scroll_y < 0.0
        {
            return None;
        }
        let rel_x = x - self.vp_x;
        let rel_y = y - self.vp_y;
        if rel_x < 0.0 || rel_y < 0.0 || rel_x >= self.vp_w || rel_y >= self.vp_h {
            return None;
        }
        let text_left = self.gutter_w + TEXT_PAD;
        if rel_x < text_left {
            return None;
        }
        let right_reserved = SCROLLBAR_W + if self.minimap { MINIMAP_W } else { 0.0 };
        if rel_x >= self.vp_w - right_reserved {
            return None;
        }
        let text_x = rel_x - text_left + self.scroll_x;
        if !text_x.is_finite() || text_x < 0.0 {
            return None;
        }
        let target_disp_f = (text_x / self.char_w).floor();
        if target_disp_f < 0.0 || target_disp_f > usize::MAX as f32 {
            return None;
        }
        let target_disp = target_disp_f as usize;
        let raw_row_f = ((rel_y + self.scroll_y) / LINE_H).floor();
        if !raw_row_f.is_finite() || raw_row_f < 0.0 || raw_row_f > usize::MAX as f32 {
            return None;
        }
        let raw_row = raw_row_f as usize;

        if let Some(wrap) = wrap {
            if raw_row >= wrap.row_count() {
                return None;
            }
            let row = wrap.row(raw_row)?;
            let line_text = doc.line(row.line);
            let col = raw_col_in_span(&line_text, row.start_col, row.end_col, target_disp)?;
            return Some(Position::new(row.line, col));
        }
        if raw_row >= doc.line_count() {
            return None;
        }
        let line_text = doc.line(raw_row);
        let col = raw_col_in_span(&line_text, 0, usize::MAX, target_disp)?;
        Some(Position::new(raw_row, col))
    }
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

fn lsp_range_from_positions(doc: &TextDocument, start: Position, end: Position) -> LspRange {
    let start_line = doc.line(start.line);
    let end_line = doc.line(end.line);
    LspRange {
        start: LspPosition {
            line: start.line as u32,
            character: utf16_col(&start_line, start.col),
        },
        end: LspPosition {
            line: end.line as u32,
            character: utf16_col(&end_line, end.col),
        },
    }
}

fn local_selection_chain(doc: &TextDocument, pos: Position) -> Vec<LspRange> {
    doc.local_selection_ranges(pos)
        .into_iter()
        .map(|(start, end)| lsp_range_from_positions(doc, start, end))
        .collect()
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

fn signature_help_state(help: SignatureHelpData, pos: Position, path: PathBuf) -> SignatureHelpState {
    let selected_signature = help
        .active_signature
        .min(help.signatures.len().saturating_sub(1));
    let active_parameter = help
        .signatures
        .get(selected_signature)
        .and_then(|sig| sig.active_parameter)
        .unwrap_or(help.active_parameter);
    SignatureHelpState {
        data: help.clone(),
        help,
        pos,
        path,
        selected_signature,
        active_parameter,
    }
}

const MAX_SIGNATURE_CONTEXT_SIGNATURES: usize = 8;
const MAX_SIGNATURE_CONTEXT_PARAMETERS: usize = 32;
const MAX_SIGNATURE_CONTEXT_TEXT_BYTES: usize = 4096;

fn truncate_signature_context_text(text: &str) -> String {
    if text.len() <= MAX_SIGNATURE_CONTEXT_TEXT_BYTES {
        return text.to_string();
    }
    let mut keep = MAX_SIGNATURE_CONTEXT_TEXT_BYTES;
    while keep > 0 && !text.is_char_boundary(keep) {
        keep -= 1;
    }
    text[..keep].to_string()
}

/// Whether typing `ch` should auto-trigger signature help. When a direct LSP
/// server declares no trigger characters (or no client is attached), fall back
/// to the common `(` and `,` characters. While a popup is open, retrigger
/// characters are also active; per LSP, every trigger character is also a
/// retrigger character.
fn signature_help_trigger_matches(
    ch: char,
    active: bool,
    capability: &ProviderCapability,
) -> bool {
    if !capability.enabled {
        return false;
    }
    let trigger = ch.to_string();
    let matches = |list: &[String]| {
        list.iter()
            .any(|candidate| candidate == &trigger || candidate.ends_with(&trigger))
    };
    let has_triggers = !capability.trigger_characters.is_empty();
    let has_retriggers = active && !capability.retrigger_characters.is_empty();
    if has_triggers && matches(&capability.trigger_characters) {
        return true;
    }
    if has_retriggers && matches(&capability.retrigger_characters) {
        return true;
    }
    if has_triggers || has_retriggers {
        return false;
    }
    matches!(ch, '(' | ',')
}

/// Build the LSP `SignatureHelpContext.activeSignatureHelp` payload from the
/// popup currently shown, bounded to keep request size small.
fn signature_help_active_context(state: &SignatureHelpState) -> serde_json::Value {
    let mut signatures = Vec::new();
    for sig in state
        .help
        .signatures
        .iter()
        .take(MAX_SIGNATURE_CONTEXT_SIGNATURES)
    {
        let parameters: Vec<serde_json::Value> = sig
            .parameters
            .iter()
            .take(MAX_SIGNATURE_CONTEXT_PARAMETERS)
            .map(|param| {
                let mut param_json = json!({
                    "label": truncate_signature_context_text(&param.label),
                });
                if !param.documentation.is_empty() {
                    param_json["documentation"] =
                        json!(truncate_signature_context_text(&param.documentation));
                }
                param_json
            })
            .collect();
        let mut sig_json = json!({
            "label": truncate_signature_context_text(&sig.label),
            "parameters": parameters,
        });
        if !sig.documentation.is_empty() {
            sig_json["documentation"] =
                json!(truncate_signature_context_text(&sig.documentation));
        }
        if let Some(active) = sig.active_parameter {
            sig_json["activeParameter"] = json!(active);
        }
        signatures.push(sig_json);
    }
    json!({
        "signatures": signatures,
        "activeSignature": state.selected_signature,
        "activeParameter": state.active_parameter,
    })
}

impl Workbench {
    pub(super) fn diag_key(path: &Path) -> PathBuf {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    }

    /// Compare paths without paying `canonicalize()` (a filesystem syscall)
    /// when the paths are already identical, which is the common case on every
    /// mouse move, keystroke and rendered frame.
    fn same_path(a: &Path, b: &Path) -> bool {
        a == b || Self::diag_key(a) == Self::diag_key(b)
    }

    fn lsp_demand_key(&self) -> usize {
        workbench_lsp_key(self)
    }

    /// Queue a demand for an LSP server for `lang`. The render loop consumes
    /// it in `ensure_lsp_services`; no-op once a server is running, spawning
    /// or has failed for the language.
    fn demand_lsp_lang(&self, lang: Language) {
        if lang == Language::Plain
            || self.lsp_clients.contains_key(&lang)
            || self.lsp_spawning.contains(&lang)
            || self.lsp_failed.contains(&lang)
        {
            return;
        }
        queue_lsp_demand(self.lsp_demand_key(), lang);
    }

    fn ensure_lsp_for_active(&mut self, cx: &mut Context<Self>) {
        if let Some(lang) = self.active_doc().map(|o| o.doc.language) {
            self.demand_lsp_lang(lang);
        }
        self.ensure_lsp_services(cx);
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
        Some(ServerSpec {
            language_id: id.to_string(),
            command,
            root: self.workspace.root.clone(),
        })
    }

    /// Spawn language servers for languages requested since the previous
    /// poll. Startup-opened documents never spawn servers on their own; an
    /// edit, save, explicit command or feature request queues a demand.
    pub(super) fn ensure_lsp_services(&mut self, cx: &mut Context<Self>) {
        let key = self.lsp_demand_key();
        let wanted = take_lsp_demands(key);
        for lang in wanted {
            if lang == Language::Plain
                || self.lsp_clients.contains_key(&lang)
                || self.lsp_spawning.contains(&lang)
                || self.lsp_failed.contains(&lang)
            {
                continue;
            }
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
            let generation = next_spawn_generation(key, lang);
            let sender = cx.ui_sender();
            let weak = cx.weak_entity();
            let callback: LspCallback = Arc::new(move |event| {
                let sender = sender.clone();
                sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        if !spawn_generation_matches(key, lang, generation) {
                            return;
                        }
                        wb.on_lsp_event(lang, event, cx);
                        cx.notify();
                    });
                });
            });
            let cb = callback.clone();
            let spawned = thread::Builder::new()
                .name(format!("bucode-lsp-{}", lang.name()))
                .spawn(move || {
                    if spec.command.is_empty() {
                        cb(LspEvent::Failed {
                            error: "empty server command".into(),
                        });
                        return;
                    }
                    if !command_available(&spec.command[0]) {
                        cb(LspEvent::Failed {
                            error: format!("language server not found: {}", spec.command[0]),
                        });
                        return;
                    }
                    // `LspClient::start` emits `Started` synchronously before
                    // returning, so only report startup failures here.
                    if let Err(error) = LspClient::start(&spec, cb.clone()) {
                        cb(LspEvent::Failed { error });
                    }
                });
            if let Err(error) = spawned {
                callback(LspEvent::Failed {
                    error: format!("cannot start language server thread: {error}"),
                });
            }
        }
    }

    /// A language server asked the client to re-pull cached document data.
    /// Clear the matching single-slot request trackers and poll immediately
    /// when the refreshed language is active so the next response replaces
    /// the overlay even if the document version did not change.
    fn on_lsp_refresh(&mut self, lang: Language, kind: LspRefreshKind) {
        match kind {
            LspRefreshKind::SemanticTokens => self.lsp_semantic_tokens_requested = None,
            LspRefreshKind::InlayHints => self.lsp_inlay_hints_requested = None,
            LspRefreshKind::CodeLenses => self.lsp_code_lenses_requested = None,
            LspRefreshKind::FoldingRanges => self.fold_ranges_requested = None,
        }
        let active_lang = self.active.map(|idx| self.docs[idx].doc.language);
        if active_lang == Some(lang) {
            self.refresh_active_wrap();
            self.poll_document_language_features();
        }
    }

    pub(super) fn on_lsp_event(
        &mut self,
        lang: Language,
        event: LspEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            LspEvent::Started { client } => {
                if !self.lsp_spawning.remove(&lang) {
                    // Late event from a spawn that was shut down or superseded.
                    client.shutdown();
                    return;
                }
                self.lsp_failed.remove(&lang);
                self.lsp_clients.insert(lang, client);
                self.lsp_open_docs(lang);
                let pending = take_pending_formats(self.lsp_demand_key(), lang);
                for entry in pending {
                    self.dispatch_pending_format(entry);
                }
            }
            LspEvent::Failed { error } => {
                let was_spawning = self.lsp_spawning.remove(&lang);
                let client = self.lsp_clients.remove(&lang);
                if !was_spawning && client.is_none() {
                    return;
                }
                let had_client = client.is_some();
                if let Some(client) = client {
                    client.shutdown();
                }
                self.lsp_failed.insert(lang);
                self.lsp_open_docs.retain(|(l, _), _| *l != lang);
                let key = self.lsp_demand_key();
                let pending = take_pending_formats(key, lang);
                clear_lsp_thread_state_for_lang(key, lang);
                for entry in pending {
                    self.dispatch_pending_format(entry);
                }
                self.workspace_symbol_generation =
                    self.workspace_symbol_generation.wrapping_add(1);
                self.workspace_symbol_pending = 0;
                self.workspace_symbol_results.clear();
                self.status_message =
                    Some(format!("Language server ({}) failed: {}", lang.name(), error));
                if had_client {
                    self.push_output(format!("LSP [{}] failed: {error}", lang.name()));
                } else {
                    self.push_output(format!(
                        "LSP [{}] failed to start: {error}",
                        lang.name()
                    ));
                }
            }
            LspEvent::Initialized => {
                self.status_message = Some(format!("Language server ready: {}", lang.name()));
                self.push_output(format!("LSP [{}] initialized", lang.name()));
            }
            LspEvent::Response { tag, result } => self.on_lsp_response(tag, result, cx),
            LspEvent::Diagnostics { path, diagnostics } => {
                if diagnostics.is_empty() {
                    self.diagnostics.remove(&path);
                } else {
                    self.diagnostics.insert(path, diagnostics);
                }
                self.diagnostic_counts_cache.set(None);
            }
            LspEvent::Log { level, message } => {
                if level <= 2 {
                    self.status_message = Some(message.clone());
                }
                self.push_output(message);
            }
            LspEvent::Refresh { kind } => self.on_lsp_refresh(lang, kind),
            LspEvent::Exited { code } => {
                let was_spawning = self.lsp_spawning.remove(&lang);
                let client = self.lsp_clients.remove(&lang);
                clear_lsp_thread_state_for_lang(self.lsp_demand_key(), lang);
                if !was_spawning && client.is_none() {
                    return;
                }
                if let Some(client) = client {
                    client.shutdown();
                }
                self.lsp_failed.insert(lang);
                self.lsp_open_docs.retain(|(l, _), _| *l != lang);
                self.workspace_symbol_generation =
                    self.workspace_symbol_generation.wrapping_add(1);
                self.workspace_symbol_pending = 0;
                self.workspace_symbol_results.clear();
                if let Some(code) = code {
                    self.push_output(format!("LSP [{}] exited with code {code}", lang.name()));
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

    pub(super) fn lsp_did_open(&mut self, idx: usize) {
        let (lang, path, key) = {
            let Some(open) = self.docs.get(idx) else {
                return;
            };
            let Some(path) = open.doc.path.clone() else {
                return;
            };
            let lang = open.doc.language;
            (lang, path.clone(), (lang, Self::diag_key(&path)))
        };
        if self.lsp_open_docs.contains_key(&key) {
            return;
        }
        let Some(client) = self.lsp_clients.get(&lang).cloned() else {
            return;
        };
        let Some(lang_id) = lang.lsp_id() else {
            return;
        };
        let Some(open) = self.docs.get(idx) else {
            return;
        };
        client.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri_from_path(&path),
                    "languageId": lang_id,
                    "version": open.doc.version,
                    "text": open.doc.text(),
                }
            }),
        );
        self.lsp_open_docs.insert(key, open.doc.version);
    }

    pub(super) fn lsp_did_save(&self, path: &Path) {
        let Some(open) = self
            .docs
            .iter()
            .find(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == Self::diag_key(path)))
        else {
            return;
        };
        let lang = open.doc.language;
        if lang != Language::Plain
            && !self.lsp_clients.contains_key(&lang)
            && !self.lsp_spawning.contains(&lang)
            && !self.lsp_failed.contains(&lang)
        {
            queue_lsp_demand(self.lsp_demand_key(), lang);
        }
        let Some(client) = self.lsp_clients.get(&lang) else {
            return;
        };
        client.notify(
            "textDocument/didSave",
            json!({ "textDocument": { "uri": uri_from_path(path) } }),
        );
    }

    pub(super) fn lsp_did_close(&mut self, path: &Path, lang: Language) {
        let key = Self::diag_key(path);
        if self.lsp_open_docs.remove(&(lang, key.clone())).is_some() {
            if let Some(client) = self.lsp_clients.get(&lang) {
                client.notify(
                    "textDocument/didClose",
                    json!({ "textDocument": { "uri": uri_from_path(path) } }),
                );
            }
        }
        self.diagnostics.remove(&key);
        self.diagnostic_counts_cache.set(None);
        if self
            .completion
            .as_ref()
            .is_some_and(|c| Self::diag_key(&c.path) == key)
        {
            self.completion = None;
            self.auto_completion_pending = false;
            self.completion_refresh_pending = false;
        }
        if self
            .hover
            .as_ref()
            .is_some_and(|h| Self::diag_key(&h.path) == key)
        {
            self.hover = None;
        }
        if self
            .hover_pending
            .as_ref()
            .is_some_and(|(p, _)| Self::diag_key(p) == key)
        {
            self.hover_pending = None;
            self.hover_generation = self.hover_generation.wrapping_add(1);
        }
        if self
            .hover_requested
            .as_ref()
            .is_some_and(|(p, _)| Self::diag_key(p) == key)
        {
            self.hover_requested = None;
        }
        if self
            .signature_help
            .as_ref()
            .is_some_and(|s| Self::diag_key(&s.path) == key)
        {
            self.signature_help = None;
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
            .linked_editing_requested
            .as_ref()
            .is_some_and(|(p, _, _)| *p == key)
        {
            self.linked_editing_requested = None;
        }
        if self
            .on_type_pending
            .as_ref()
            .is_some_and(|(p, _, _)| Self::diag_key(p) == key)
        {
            self.on_type_pending = None;
        }
        if self
            .color_requested
            .as_ref()
            .is_some_and(|(p, _)| *p == key)
        {
            self.color_requested = None;
        }
        if self
            .fold_ranges_requested
            .as_ref()
            .is_some_and(|(p, _)| *p == key)
        {
            self.fold_ranges_requested = None;
        }
        if self
            .lsp_semantic_tokens_requested
            .as_ref()
            .is_some_and(|(p, _)| *p == key)
        {
            self.lsp_semantic_tokens_requested = None;
        }
        if self
            .lsp_inlay_hints_requested
            .as_ref()
            .is_some_and(|(p, _)| *p == key)
        {
            self.lsp_inlay_hints_requested = None;
        }
        if self
            .lsp_code_lenses_requested
            .as_ref()
            .is_some_and(|(p, _)| *p == key)
        {
            self.lsp_code_lenses_requested = None;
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
            open.doc_highlights.clear();
            open.doc_links.clear();
            open.doc.clear_linked_editing();
            open.color_infos.clear();
            open.provider_fold_ranges.clear();
            open.provider_fold_ranges_version = None;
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
            let (lang, path, key, version) = {
                let open = &self.docs[idx];
                let Some(path) = open.doc.path.clone() else {
                    continue;
                };
                let lang = open.doc.language;
                (
                    lang,
                    path.clone(),
                    (lang, Self::diag_key(&path)),
                    open.doc.version,
                )
            };
            if !self.lsp_clients.contains_key(&lang) {
                if lang != Language::Plain
                    && !self.lsp_spawning.contains(&lang)
                    && !self.lsp_failed.contains(&lang)
                {
                    queue_lsp_demand(self.lsp_demand_key(), lang);
                }
                continue;
            }
            if !self.lsp_open_docs.contains_key(&key) {
                self.lsp_did_open(idx);
            }
            let Some(&stored) = self.lsp_open_docs.get(&key) else {
                continue;
            };
            if version <= stored {
                continue;
            }
            let Some(client) = self.lsp_clients.get(&lang).cloned() else {
                continue;
            };
            let open = &self.docs[idx];
            let changes = open.doc.changes();
            let incremental = version.wrapping_sub(stored) == changes.len() as u64
                && !changes.is_empty();
            let content_changes: Vec<serde_json::Value> = if incremental {
                changes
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
                    .collect()
            } else {
                vec![json!({ "text": open.doc.text() })]
            };
            let uri = uri_from_path(&path);
            client.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": content_changes,
                }),
            );
            self.lsp_open_docs.insert(key, version);
        }
    }

    /// Clear the per-document incremental change log after every consumer
    /// (LSP and extension host) has sent this render's batch.
    pub(super) fn clear_doc_changes(&mut self) {
        for open in &mut self.docs {
            open.doc.clear_changes();
        }
    }

    pub(super) fn lsp_can_format(&self, lang: Language) -> bool {
        if let Some(client) = self.lsp_clients.get(&lang) {
            return client.capabilities().formatting;
        }
        lang != Language::Plain
            && !self.lsp_failed.contains(&lang)
            && self.lsp_spec_for(lang).is_some()
    }

    pub(super) fn flush_pending_completion(&mut self, cx: &mut Context<Self>) {
        if !self.auto_completion_pending && !self.completion_refresh_pending {
            return;
        }
        let auto_pending = self.auto_completion_pending;
        let refresh_pending = self.completion_refresh_pending;
        self.auto_completion_pending = false;
        self.completion_refresh_pending = false;
        // Explicit popups own the key flow; never inject an auto request while
        // one is open.
        if self.completion.as_ref().is_some_and(|c| !c.auto) {
            return;
        }
        if refresh_pending
            && !auto_pending
            && !self.completion.as_ref().is_some_and(|c| c.auto)
        {
            return;
        }
        let Some(idx) = self.active else { return };
        let open = &self.docs[idx];
        let Some(path) = open.doc.path.clone() else {
            return;
        };
        if open.has_multi_cursor() {
            return;
        }
        let lang = open.doc.language;
        let pos = open.doc.cursor();
        let version = open.doc.version;
        if let Some(state) = self.completion.as_ref() {
            if !(state.auto && Self::same_path(&state.path, &path)) {
                return;
            }
        }
        self.demand_lsp_lang(lang);
        self.ensure_lsp_services(cx);
        let trigger_character = self.auto_completion_trigger_char.take();
        let trigger_kind = if refresh_pending {
            3
        } else if trigger_character.is_some() {
            2
        } else {
            1
        };
        let sent = self.send_completion_request(
            idx,
            path,
            lang,
            pos,
            version,
            true,
            trigger_kind,
            trigger_character,
        );
        if !sent && self.lsp_spawning.contains(&lang) {
            self.auto_completion_pending |= auto_pending;
            self.completion_refresh_pending |= refresh_pending;
            self.auto_completion_trigger_char = trigger_character;
        }
    }

    pub(super) fn lsp_shutdown_all(&mut self) {
        for (_, client) in self.lsp_clients.drain() {
            client.shutdown();
        }
        self.lsp_spawning.clear();
        self.lsp_failed.clear();
        self.lsp_open_docs.clear();
        self.lsp_workspace_edit_generation = self.lsp_workspace_edit_generation.wrapping_add(1);
        self.diagnostics.clear();
        self.diagnostic_counts_cache.set(None);
        self.completion = None;
        self.auto_completion_pending = false;
        self.auto_completion_trigger_char = None;
        self.completion_refresh_pending = false;
        self.hover = None;
        self.hover_pending = None;
        self.hover_requested = None;
        self.hover_generation = self.hover_generation.wrapping_add(1);
        self.workspace_symbol_generation = self.workspace_symbol_generation.wrapping_add(1);
        self.workspace_symbol_pending = 0;
        self.workspace_symbol_results.clear();
        self.signature_help = None;
        self.signature_help_pending = false;
        self.signature_help_pending_trigger = None;
        self.highlight_requested = None;
        self.link_requested = None;
        self.linked_editing_requested = None;
        self.on_type_pending = None;
        self.color_requested = None;
        self.fold_ranges_requested = None;
        self.lsp_semantic_tokens_requested = None;
        self.lsp_inlay_hints_requested = None;
        self.lsp_code_lenses_requested = None;
        self.selection_chain = None;
        self.selection_pending = None;
        for open in &mut self.docs {
            open.doc_highlights.clear();
            open.doc_links.clear();
            open.doc.clear_linked_editing();
            open.color_infos.clear();
            open.provider_fold_ranges.clear();
            open.provider_fold_ranges_version = None;
        }
        self.references.clear();
        self.line_preview_cache.clear();
        self.code_actions.clear();
        self.close_hierarchy();
        self.rename_target = None;
        clear_lsp_thread_state(self.lsp_demand_key());
    }

    // ---- requests -----------------------------------------------------------

    /// Poll document-scoped language providers (highlights, links, colors,
    /// folding ranges) for the active document. Inlay hints, code lenses and
    /// semantic tokens are polled through the extension-host pending requests
    /// in `refresh_active_wrap`.
    pub(super) fn poll_document_language_features(&mut self) {
        let Some(idx) = self.active else { return };
        let lang = self.docs[idx].doc.language;
        if !self.lsp_clients.contains_key(&lang)
            && !(self.exthost_ready && self.exthost.is_some())
        {
            return;
        }
        let Some(path) = self.docs[idx].doc.path.clone() else {
            self.on_type_pending = None;
            return;
        };
        let version = self.docs[idx].doc.version;
        let key = Self::diag_key(&path);
        let language_id = lang.lsp_id().unwrap_or("plaintext");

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
                    language_id,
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

        // Linked editing ranges: single collapsed cursor, cursor + version
        // keyed. Once active, edits inside the reference range keep the
        // existing linked state instead of re-requesting.
        let linked_cursor_ok = !self.docs[idx].has_multi_cursor()
            && self.docs[idx].doc.selected_range().is_none();
        if !linked_cursor_ok {
            self.linked_editing_requested = None;
            if self.docs[idx].doc.linked_editing_active() {
                self.docs[idx].doc.clear_linked_editing();
            }
        } else if self.docs[idx].doc.linked_editing_active()
            && self.docs[idx].doc.linked_editing_reference_contains(cursor)
        {
            // Mirrored edits update every range atomically in the model.
        } else {
            if self.docs[idx].doc.linked_editing_active() {
                self.docs[idx].doc.clear_linked_editing();
            }
            let can_request = if let Some(client) = self.lsp_clients.get(&lang) {
                client.capabilities().linked_editing
            } else {
                self.exthost_ready && self.exthost.is_some()
            };
            let requested_same = self
                .linked_editing_requested
                .as_ref()
                .is_some_and(|(p, v, c)| *p == key && *v == version && *c == cursor);
            if can_request && !requested_same {
                let line_text = self.docs[idx].doc.line(cursor.line).into_owned();
                let character = utf16_col(&line_text, cursor.col);
                let tag = LspRequestTag::LinkedEditingRange {
                    path: path.clone(),
                    version,
                    pos: cursor,
                };
                let sent = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
                    client.request(
                        "textDocument/linkedEditingRange",
                        json!({
                            "textDocument": { "uri": uri_from_path(&path) },
                            "position": { "line": cursor.line, "character": character },
                        }),
                        tag,
                    );
                    true
                } else {
                    self.send_ext_language_request(
                        "linkedEditingRange",
                        &path,
                        language_id,
                        cursor.line as u32,
                        character,
                        None,
                        json!({}),
                        tag,
                    )
                };
                if sent {
                    self.linked_editing_requested = Some((key.clone(), version, cursor));
                }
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
                    language_id,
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

        // Colors: document-scoped, version keyed.
        self.poll_document_colors(idx, &path, &key, version, lang);

        // Folding ranges: document-scoped, version keyed. Direct LSP ranges
        // merge with heuristic/extension folds in `refresh_active_wrap`.
        let supports_folding = self
            .lsp_clients
            .get(&lang)
            .is_some_and(|client| client.capabilities().folding_range);
        if supports_folding
            && !self
                .fold_ranges_requested
                .as_ref()
                .is_some_and(|(p, v)| *p == key && *v == version)
            && self.docs[idx].doc.line_count() <= crate::model::viewmap::MAX_WRAP_LINES
        {
            if let Some(client) = self.lsp_clients.get(&lang).cloned() {
                client.request(
                    "textDocument/foldingRange",
                    json!({ "textDocument": { "uri": uri_from_path(&path) } }),
                    LspRequestTag::FoldingRange {
                        path: path.clone(),
                        version,
                    },
                );
                self.fold_ranges_requested = Some((key.clone(), version));
            }
        }

        // Semantic tokens: full or delta request, version keyed. Direct LSP
        // tokens share the same overlay cache as extension-provider tokens.
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            let caps = client.capabilities();
            if caps.semantic_tokens.enabled
                && caps.semantic_tokens.full
                && self.docs[idx].doc.line_count() <= crate::model::syntax::MAX_SYNTAX_LINES
                && !self
                    .lsp_semantic_tokens_requested
                    .as_ref()
                    .is_some_and(|(p, v)| *p == key && *v == version)
            {
                let previous_result_id = if caps.semantic_tokens.delta
                    && self.docs[idx].semantic_tokens_raw.is_some()
                {
                    self.docs[idx].semantic_tokens_result_id.clone()
                } else {
                    None
                };
                if let Some(previous_result_id) = previous_result_id {
                    client.request(
                        "textDocument/semanticTokens/full/delta",
                        json!({
                            "textDocument": { "uri": uri_from_path(&path) },
                            "previousResultId": previous_result_id,
                        }),
                        LspRequestTag::SemanticTokensDelta {
                            path: path.clone(),
                            version,
                            previous_result_id,
                        },
                    );
                } else {
                    client.request(
                        "textDocument/semanticTokens/full",
                        json!({ "textDocument": { "uri": uri_from_path(&path) } }),
                        LspRequestTag::SemanticTokens {
                            path: path.clone(),
                            version,
                        },
                    );
                }
                self.lsp_semantic_tokens_requested = Some((key.clone(), version));
            }
        }

        // Inlay hints and code lenses: document-scoped, version keyed.
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            let caps = client.capabilities();
            let line_count = self.docs[idx].doc.line_count();
            let within_limit = line_count <= crate::model::syntax::MAX_SYNTAX_LINES;
            if caps.inlay_hint
                && within_limit
                && !self
                    .lsp_inlay_hints_requested
                    .as_ref()
                    .is_some_and(|(p, v)| *p == key && *v == version)
            {
                let end_line = line_count.saturating_sub(1);
                let last_text = self.docs[idx].doc.line(end_line).into_owned();
                let end_character = utf16_col(&last_text, last_text.chars().count());
                client.request(
                    "textDocument/inlayHint",
                    json!({
                        "textDocument": { "uri": uri_from_path(&path) },
                        "range": {
                            "start": { "line": 0, "character": 0 },
                            "end": { "line": end_line, "character": end_character }
                        }
                    }),
                    LspRequestTag::InlayHints {
                        path: path.clone(),
                        version,
                    },
                );
                self.lsp_inlay_hints_requested = Some((key.clone(), version));
            }
            if caps.code_lens
                && within_limit
                && !self
                    .lsp_code_lenses_requested
                    .as_ref()
                    .is_some_and(|(p, v)| *p == key && *v == version)
            {
                client.request(
                    "textDocument/codeLens",
                    json!({ "textDocument": { "uri": uri_from_path(&path) } }),
                    LspRequestTag::CodeLenses {
                        path: path.clone(),
                        version,
                    },
                );
                self.lsp_code_lenses_requested = Some((key.clone(), version));
            }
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
            .is_some_and(|(p, v)| p.as_path() == key && *v == version)
        {
            return;
        }
        self.docs[idx].color_infos.clear();
        let tag = LspRequestTag::DocumentColor {
            path: path.to_path_buf(),
            version,
        };
        let sent = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/documentColor",
                json!({ "textDocument": { "uri": uri_from_path(path) } }),
                tag,
            );
            true
        } else {
            self.send_ext_language_request(
                "documentColor",
                path,
                lang.lsp_id().unwrap_or("plaintext"),
                0,
                0,
                None,
                json!({}),
                tag,
            )
        };
        if sent {
            self.color_requested = Some((key.to_path_buf(), version));
        }
    }

    /// Queue an on-type formatting request for a typed character. The request
    /// is sent from `flush_pending_on_type_formatting` after document changes
    /// have been synced to language servers and extension hosts.
    pub(super) fn lsp_trigger_on_type_formatting(&mut self, ch: char) {
        let Some(open) = self.active_doc() else { return };
        if open.has_multi_cursor() {
            return;
        }
        let Some(path) = open.doc.path.clone() else {
            return;
        };
        self.on_type_pending = Some((path, open.doc.version, ch));
    }

    pub(super) fn flush_pending_on_type_formatting(&mut self) {
        let Some((pending_path, pending_version, ch)) = self.on_type_pending.take() else {
            return;
        };
        let Some(idx) = self.active else { return };
        let version = self.docs[idx].doc.version;
        let Some(path) = self.docs[idx].doc.path.clone() else {
            return;
        };
        if pending_version == version && Self::same_path(&pending_path, &path) {
            let lang = self.docs[idx].doc.language;
            self.send_on_type_formatting_request(idx, &path, lang, version, ch);
        }
    }

    fn send_on_type_formatting_request(
        &mut self,
        idx: usize,
        path: &Path,
        lang: Language,
        version: u64,
        ch: char,
    ) {
        self.demand_lsp_lang(lang);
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

    /// Request a color presentation for the color decorator at `color_idx` in
    /// document `idx`; the first returned presentation's edits are applied.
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

    /// Open the document link containing `pos`, if any. Local file targets
    /// load in the editor; other targets are surfaced in the status bar.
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
        let Some(link) = link else { return false };
        if let Some(path) = link.path {
            if path.exists() {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                if self.load_file_checked(&path) {
                    self.sync_navigation_location(super::navigation::NavReason::Navigation);
                    self.status_message = Some(format!("Opened link: {name}"));
                    return true;
                }
                return false;
            }
        }
        if let Some(target) = link.target {
            self.status_message = Some(format!("Link: {target}"));
            return true;
        }
        false
    }

    fn active_doc_lsp_target(&self) -> Option<(usize, PathBuf, Language, Position)> {
        let idx = self.active?;
        let open = self.docs.get(idx)?;
        let path = open.doc.path.clone()?;
        Some((idx, path, open.doc.language, open.doc.cursor()))
    }

    pub(super) fn lsp_goto_definition(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_for_active(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let version = self.docs[idx].doc.version;
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/definition",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                }),
                LspRequestTag::Definition {
                    path: path.clone(),
                    pos,
                    version,
                },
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
                version,
            },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_completion_request(
        &mut self,
        idx: usize,
        path: PathBuf,
        lang: Language,
        pos: Position,
        version: u64,
        auto: bool,
        trigger_kind: u32,
        trigger_character: Option<char>,
    ) -> bool {
        // Requests can be issued from key handlers before the next render's
        // sync pass. Flush pending didChange notifications first so the server
        // never answers completion from a stale document version.
        self.lsp_sync_changes();
        let Some(open) = self.docs.get(idx) else {
            return false;
        };
        if open.doc.version != version {
            return false;
        }
        let line_text = open.doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        let trigger_text = trigger_character.map(|c| c.to_string());
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            let mut context = json!({ "triggerKind": trigger_kind });
            if let Some(ch) = &trigger_text {
                context["triggerCharacter"] = json!(ch);
            }
            client.request(
                "textDocument/completion",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                    "context": context,
                }),
                LspRequestTag::Completion {
                    path: path.clone(),
                    pos,
                    version,
                    auto,
                },
            );
            true
        } else {
            false
        };
        // Extension providers use VS Code's CompletionTriggerKind enum:
        // Invoke = 0, TriggerCharacter = 1, TriggerForIncompleteCompletions = 2.
        let ext_trigger_kind = match trigger_kind {
            2 => 1,
            3 => 2,
            _ => 0,
        };
        let mut ext_context = json!({ "triggerKind": ext_trigger_kind });
        if let Some(ch) = &trigger_text {
            ext_context["triggerCharacter"] = json!(ch);
        }
        let sent_ext = self.request_ext_language_with_context(
            "completion",
            &path,
            Some(pos),
            ext_context,
            ExtLanguagePending::Completion {
                path: path.clone(),
                pos,
                version,
                auto,
            },
        );
        sent_lsp || sent_ext
    }

    pub(super) fn lsp_trigger_completion(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_for_active(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let version = self.docs[idx].doc.version;
        self.dismiss_auto_completion();
        self.completion = None;
        let sent = self.send_completion_request(idx, path, lang, pos, version, false, 1, None);
        if !sent {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    fn dispatch_hover_request(
        &mut self,
        idx: usize,
        path: PathBuf,
        lang: Language,
        pos: Position,
        version: u64,
        explicit: bool,
        cx: &mut Context<Self>,
    ) {
        self.demand_lsp_lang(lang);
        self.ensure_lsp_services(cx);
        if self.active != Some(idx) {
            return;
        }
        let character = {
            let Some(open) = self.docs.get(idx) else {
                return;
            };
            let Some(active_path) = open.doc.path.as_ref() else {
                return;
            };
            if !Self::same_path(active_path, &path) {
                return;
            }
            if open.doc.version != version {
                return;
            }
            let line_text = open.doc.line(pos.line).into_owned();
            utf16_col(&line_text, pos.col)
        };
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/hover",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                }),
                LspRequestTag::Hover {
                    path: path.clone(),
                    pos,
                    version,
                },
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
                version,
            },
        );
        if sent_lsp || sent_ext {
            self.hover_requested = Some((path, pos));
        } else {
            self.hover_requested = None;
            if explicit {
                self.status_message = Some(format!("No language server for {}", lang.name()));
            }
        }
    }

    pub(super) fn lsp_request_hover(&mut self, cx: &mut Context<Self>) {
        self.lsp_cancel_hover();
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let version = self.docs[idx].doc.version;
        self.dispatch_hover_request(idx, path, lang, pos, version, true, cx);
    }

    /// Cancel hover popup, pending debounce and in-flight response tracking.
    /// Returns true if a hover popup was visible before the cancel.
    pub(super) fn lsp_cancel_hover(&mut self) -> bool {
        self.hover_generation = self.hover_generation.wrapping_add(1);
        self.hover_pending = None;
        self.hover_requested = None;
        self.hover.take().is_some()
    }

    /// Mouse down / scroll activity dismisses hover and auto-completion state
    /// without disturbing an explicit completion filter popup.
    pub(super) fn lsp_pointer_activity(&mut self) {
        let _ = self.lsp_cancel_hover();
        self.dismiss_auto_completion();
    }

    pub(super) fn lsp_mouse_hover_leave(&mut self, cx: &mut Context<Self>) {
        if self.lsp_cancel_hover() {
            cx.notify();
        }
    }

    fn hover_target_at(&self, x: f32, y: f32) -> Option<(usize, PathBuf, Position, Language, u64)> {
        let idx = self.active?;
        let open = self.docs.get(idx)?;
        let path = open.doc.path.clone()?;
        let wrap_valid = open.wrap_key.as_ref().map(|k| k.0) == Some(open.doc.version);
        let wrap = if wrap_valid {
            open.wrap.as_ref().filter(|w| w.row_count() > 0)
        } else {
            None
        };
        let hitbox = HoverHitbox {
            vp_x: self.geom.vp_x,
            vp_y: self.geom.vp_y,
            vp_w: self.geom.vp_w,
            vp_h: self.geom.vp_h,
            gutter_w: self.gutter_w,
            scroll_x: open.scroll_x,
            scroll_y: open.scroll_y,
            char_w: self.char_w,
            minimap: self.doc_bool_setting(idx, "editor.minimap.enabled", self.settings.minimap),
        };
        let pos = hitbox.hit_test(&open.doc, wrap, x, y)?;
        Some((idx, path, pos, open.doc.language, open.doc.version))
    }

    pub(super) fn lsp_mouse_hover_move(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        let Some((_idx, path, pos, _lang, version)) = self.hover_target_at(x, y) else {
            self.lsp_mouse_hover_leave(cx);
            return;
        };
        if let Some(hover) = self.hover.as_ref() {
            let same = hover.pos == pos
                && hover.version == version
                && Self::same_path(&hover.path, &path);
            if same {
                if self.hover_pending.take().is_some() {
                    self.hover_generation = self.hover_generation.wrapping_add(1);
                }
                self.hover_requested = None;
                return;
            }
        }
        if self.hover_pending.as_ref().is_some_and(|(pp, ppos)| {
            *ppos == pos && Self::same_path(pp, &path)
        }) {
            return;
        }
        if self.hover_requested.as_ref().is_some_and(|(rp, rpos)| {
            *rpos == pos && Self::same_path(rp, &path)
        }) {
            return;
        }
        let had_visible = self.hover.take().is_some();
        self.hover_generation = self.hover_generation.wrapping_add(1);
        self.hover_requested = None;
        let generation = self.hover_generation;
        let was_pending = self.hover_pending.is_some();
        self.hover_pending = Some((path, pos));
        if had_visible {
            cx.notify();
        }
        if was_pending {
            return;
        }
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let spawned = thread::Builder::new()
            .name("bucode-hover-debounce".into())
            .spawn(move || {
                let mut generation = generation;
                loop {
                    thread::sleep(Duration::from_millis(HOVER_DEBOUNCE_MS));
                    let (reply_tx, reply_rx) = mpsc::channel();
                    let sender = sender.clone();
                    let weak = weak.clone();
                    let sent = sender.send(move |app| {
                        let result = weak
                            .update(app, |wb, cx| -> Option<u64> {
                                if wb.hover_generation != generation {
                                    if wb.hover_pending.is_none() {
                                        return None;
                                    }
                                    return Some(wb.hover_generation);
                                }
                                let Some((path, pos)) = wb.hover_pending.take() else {
                                    return None;
                                };
                                let Some(idx) = wb.active.filter(|&i| {
                                    wb.docs
                                        .get(i)
                                        .and_then(|o| o.doc.path.as_deref())
                                        .is_some_and(|p| Self::same_path(p, &path))
                                }) else {
                                    return None;
                                };
                                let lang = wb.docs[idx].doc.language;
                                let version = wb.docs[idx].doc.version;
                                wb.dispatch_hover_request(
                                    idx, path, lang, pos, version, false, cx,
                                );
                                None
                            })
                            .flatten();
                        let _ = reply_tx.send(result);
                    });
                    if !sent {
                        return;
                    }
                    match reply_rx.recv() {
                        Ok(Some(next)) => generation = next,
                        _ => return,
                    }
                }
            });
        if spawned.is_err() {
            self.hover_pending = None;
        }
    }

    fn dismiss_auto_completion(&mut self) {
        if self.completion.as_ref().is_some_and(|c| c.auto) {
            self.completion = None;
        }
        self.auto_completion_pending = false;
        self.auto_completion_trigger_char = None;
        self.completion_refresh_pending = false;
    }

    /// Whether typing `c` in `lang` should queue auto completion. Word
    /// characters always trigger; other characters use the direct LSP
    /// server's advertised trigger list, falling back to `.` when the server
    /// is not connected or has no trigger list (extension providers).
    fn lang_triggers_completion_char(&self, lang: Language, c: char) -> bool {
        if is_word_char(c) {
            return true;
        }
        let trigger = c.to_string();
        if let Some(client) = self.lsp_clients.get(&lang) {
            let (enabled, trigger_characters) = client.with_completion_capability(|capability| {
                (capability.enabled, capability.trigger_characters.clone())
            });
            if !enabled {
                return false;
            }
            if !trigger_characters.is_empty() {
                return trigger_characters
                    .iter()
                    .any(|candidate| candidate == &trigger || candidate.ends_with(&trigger));
            }
        }
        auto_completion_trigger_char(c)
    }

    pub(super) fn lsp_after_editor_edit(
        &mut self,
        typed: Option<char>,
        cx: &mut Context<Self>,
    ) {
        let _ = self.lsp_cancel_hover();
        self.update_signature_help_anchor();
        // Explicit completion popups filter in place and leave the document
        // untouched, so post-edit sync must not disturb them.
        if self.completion.as_ref().is_some_and(|c| !c.auto) {
            return;
        }
        let active = self.active.and_then(|idx| {
            let open = self.docs.get(idx)?;
            let path = open.doc.path.clone()?;
            Some((
                idx,
                path,
                open.doc.language,
                open.doc.cursor(),
                open.doc.version,
                !open.has_multi_cursor(),
            ))
        });
        let Some((idx, path, lang, cursor, version, no_extra)) = active else {
            self.dismiss_auto_completion();
            return;
        };
        // First edit/typing starts the language server lazily. Once it is
        // spawning or running this guard avoids any TLS work per keystroke.
        if lang != Language::Plain
            && !self.lsp_clients.contains_key(&lang)
            && !self.lsp_spawning.contains(&lang)
            && !self.lsp_failed.contains(&lang)
        {
            self.demand_lsp_lang(lang);
            self.ensure_lsp_services(cx);
        }
        if let Some(c) = typed {
            if !self.lang_triggers_completion_char(lang, c) {
                self.dismiss_auto_completion();
                return;
            }
            if !is_word_char(c) {
                self.dismiss_auto_completion();
                if no_extra {
                    self.auto_completion_trigger_char = Some(c);
                    self.auto_completion_pending = true;
                }
                return;
            }
        }
        let auto_popup_valid = self.completion.as_ref().is_some_and(|c| {
            c.auto
                && Self::same_path(&c.path, &path)
                && c.pos.line == cursor.line
                && no_extra
        });
        if auto_popup_valid {
            let line_text = {
                let doc = &self.docs[idx].doc;
                doc.line(cursor.line).into_owned()
            };
            let prefix_start = completion_prefix_start(&line_text, cursor.col);
            let query = completion_prefix_query(&line_text, prefix_start, cursor.col);
            let Some(query) = query else {
                self.dismiss_auto_completion();
                if no_extra && matches!(typed, Some(c) if is_word_char(c)) {
                    self.auto_completion_pending = true;
                }
                return;
            };
            let mut refresh = false;
            if let Some(state) = self.completion.as_mut() {
                let stale = state.version != version;
                state.prefix_start = Position::new(cursor.line, prefix_start);
                state.pos = cursor;
                state.query = query;
                state.version = version;
                Self::refilter_completion(state);
                refresh = state.is_incomplete || stale;
            }
            self.auto_completion_pending = false;
            self.auto_completion_trigger_char = None;
            self.completion_refresh_pending = refresh;
            return;
        }
        self.dismiss_auto_completion();
        if no_extra && matches!(typed, Some(c) if is_word_char(c)) {
            self.auto_completion_pending = true;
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
        self.ensure_lsp_for_active(cx);
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let version = self.docs[idx].doc.version;
        let line_text = self.docs[idx].doc.line(pos.line).into_owned();
        let character = utf16_col(&line_text, pos.col);
        let trigger_text = trigger_character.map(|c| c.to_string());
        let active_help = self
            .signature_help
            .as_ref()
            .filter(|state| Self::same_path(&state.path, &path));
        let is_retrigger = active_help.is_some();
        let active_context = active_help.map(signature_help_active_context);
        let mut context = json!({
            "triggerKind": trigger_kind,
            "isRetrigger": is_retrigger,
        });
        if let Some(ch) = &trigger_text {
            context["triggerCharacter"] = json!(ch);
        }
        if let Some(help) = &active_context {
            context["activeSignatureHelp"] = help.clone();
        }
        if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/signatureHelp",
                json!({
                    "textDocument": { "uri": uri_from_path(&path) },
                    "position": { "line": pos.line, "character": character },
                    "context": context,
                }),
                LspRequestTag::SignatureHelp {
                    path: path.clone(),
                    pos,
                    version,
                },
            );
            return;
        }
        let sent_ext = self.request_ext_language_with_context(
            "signatureHelp",
            &path,
            Some(pos),
            context,
            ExtLanguagePending::SignatureHelp {
                path: path.clone(),
                pos,
                version,
            },
        );
        if !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    /// Update the active signature help anchor to the current cursor after an
    /// edit while the popup stays open.
    pub(super) fn update_signature_help_anchor(&mut self) {
        let Some((path, cursor)) = self.active_doc().and_then(|open| {
            let path = open.doc.path.clone()?;
            Some((path, open.doc.cursor()))
        }) else {
            return;
        };
        if let Some(state) = self.signature_help.as_mut() {
            if Self::same_path(&state.path, &path) {
                state.pos = cursor;
            }
        }
    }

    pub(super) fn maybe_trigger_signature_help(
        &mut self,
        ch: &str,
        cx: &mut Context<Self>,
    ) {
        let mut chars = ch.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else {
            return;
        };
        let Some((path, lang)) = self
            .active_doc()
            .and_then(|open| Some((open.doc.path.clone()?, open.doc.language)))
        else {
            return;
        };
        let active = self
            .signature_help
            .as_ref()
            .is_some_and(|state| Self::same_path(&state.path, &path));
        let trigger = if let Some(client) = self.lsp_clients.get(&lang) {
            client.with_signature_help_capability(|capability| {
                signature_help_trigger_matches(c, active, capability)
            })
        } else {
            matches!(c, '(' | ',')
        };
        if trigger {
            // Defer to after document sync in the next render so providers see
            // the inserted trigger character instead of the previous snapshot.
            self.signature_help_pending = true;
            self.signature_help_pending_trigger = Some((2, Some(c)));
            cx.notify();
        }
    }

    pub(super) fn flush_pending_signature_help(&mut self, cx: &mut Context<Self>) {
        if self.signature_help_pending {
            self.signature_help_pending = false;
            let (kind, ch) = self
                .signature_help_pending_trigger
                .take()
                .unwrap_or((1, None));
            self.lsp_trigger_signature_help(kind, ch, cx);
        }
    }

    /// Keys while the signature help popup is open. Returns true when consumed.
    pub(super) fn signature_help_key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let key = e.keystroke.key.as_str();
        let shift = e.keystroke.modifiers.shift;
        match key {
            "Escape" => {
                self.signature_help = None;
                self.signature_help_pending = false;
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
                    .unwrap_or(state.help.active_parameter);
                state.data.active_signature = state.selected_signature;
                state.data.active_parameter = state.active_parameter;
                state.help.active_signature = state.selected_signature;
                state.help.active_parameter = state.active_parameter;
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
                state.data.active_parameter = state.active_parameter;
                state.help.active_parameter = state.active_parameter;
                cx.notify();
                true
            }
            _ => false,
        }
    }

    pub(super) fn lsp_request_formatting_for(&mut self, idx: usize, path: PathBuf, save_after: bool) {
        let (version, lang) = self
            .docs
            .get(idx)
            .map(|o| (o.doc.version, o.doc.language))
            .unwrap_or((0, Language::Plain));
        self.demand_lsp_lang(lang);
        let sent_lsp = if self.docs.get(idx).is_some() {
            if let Some(client) = self.lsp_clients.get(&lang).cloned() {
                client.request(
                    "textDocument/formatting",
                    json!({
                        "textDocument": { "uri": uri_from_path(&path) },
                        "options": { "tabSize": 4, "insertSpaces": true },
                    }),
                    LspRequestTag::Formatting {
                        path: path.clone(),
                        save_after,
                        version,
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
                version,
            },
        );
        if !sent_lsp && !sent_ext && save_after {
            let can_spawn = lang != Language::Plain
                && !self.lsp_failed.contains(&lang)
                && !self.lsp_clients.contains_key(&lang)
                && (self.lsp_spawning.contains(&lang) || self.lsp_spec_for(lang).is_some());
            if can_spawn {
                queue_pending_format(self.lsp_demand_key(), lang, path, save_after);
                return;
            }
            self.formatting_before_save = true;
            self.save_doc(idx);
            self.formatting_before_save = false;
        }
    }

    fn dispatch_pending_format(&mut self, entry: PendingFormatSave) {
        if let Some(client) = self.lsp_clients.get(&entry.lang).cloned() {
            let key = Self::diag_key(&entry.path);
            let Some(idx) = self.docs.iter().position(|o| {
                o.doc
                    .path
                    .as_ref()
                    .is_some_and(|p| Self::diag_key(p) == key)
            }) else {
                return;
            };
            if self.docs[idx].doc.language != entry.lang {
                if entry.save_after {
                    self.fallback_save_after_format(&entry.path);
                }
                return;
            }
            let version = self.docs[idx].doc.version;
            client.request(
                "textDocument/formatting",
                json!({
                    "textDocument": { "uri": uri_from_path(&entry.path) },
                    "options": { "tabSize": 4, "insertSpaces": true },
                }),
                LspRequestTag::Formatting {
                    path: entry.path,
                    save_after: entry.save_after,
                    version,
                },
            );
            return;
        }
        if entry.save_after {
            self.fallback_save_after_format(&entry.path);
        }
    }

    fn fallback_save_after_format(&mut self, path: &Path) {
        let key = Self::diag_key(path);
        let Some(idx) = self.docs.iter().position(|o| {
            o.doc
                .path
                .as_ref()
                .is_some_and(|p| Self::diag_key(p) == key)
        }) else {
            return;
        };
        self.formatting_before_save = true;
        self.save_doc(idx);
        self.formatting_before_save = false;
    }

    pub(super) fn lsp_request_symbols(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_for_active(cx);
        let Some((idx, path, lang, _)) = self.active_doc_lsp_target() else {
            return;
        };
        let version = self.docs[idx].doc.version;
        let sent_lsp = if let Some(client) = self.lsp_clients.get(&lang).cloned() {
            client.request(
                "textDocument/documentSymbol",
                json!({ "textDocument": { "uri": uri_from_path(&path) } }),
                LspRequestTag::DocumentSymbol {
                    path: path.clone(),
                    version,
                },
            );
            true
        } else {
            false
        };
        let sent_ext = self.request_ext_language(
            "documentSymbol",
            &path,
            None,
            ExtLanguagePending::DocumentSymbol {
                path: path.clone(),
                version,
            },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_request_workspace_symbols(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_for_active(cx);
        let lang = self
            .active_doc()
            .map(|o| o.doc.language)
            .unwrap_or(Language::Plain);
        let query = String::new();
        self.workspace_symbol_generation = self.workspace_symbol_generation.wrapping_add(1);
        let generation = self.workspace_symbol_generation;
        self.workspace_symbol_results.clear();
        self.workspace_symbol_pending = 0;
        let tag = LspRequestTag::WorkspaceSymbol {
            query: query.clone(),
            generation,
        };
        let clients: Vec<LspClient> = self.lsp_clients.values().cloned().collect();
        for client in clients {
            client.request(
                "workspace/symbol",
                json!({ "query": query }),
                tag.clone(),
            );
            self.workspace_symbol_pending += 1;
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
            self.workspace_symbol_pending += 1;
        }
        if self.workspace_symbol_pending == 0 {
            self.status_message =
                Some("No language server available for workspace symbols".into());
        }
    }

    pub(super) fn lsp_format_document(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_for_active(cx);
        let Some((idx, path, lang, _)) = self.active_doc_lsp_target() else {
            return;
        };
        let version = self.docs[idx].doc.version;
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
                    version,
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
                version,
            },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_format_selection(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_for_active(cx);
        let Some((idx, path, lang, _)) = self.active_doc_lsp_target() else {
            return;
        };
        let Some((start, end)) = self.docs[idx].doc.selected_range() else {
            self.status_message = Some("No selection to format".into());
            return;
        };
        let version = self.docs[idx].doc.version;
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
                LspRequestTag::RangeFormatting {
                    path: path.clone(),
                    version,
                },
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
            ExtLanguagePending::FormattingRange {
                path: path.clone(),
                version,
            },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    fn apply_selection_range(&mut self, idx: usize, range: LspRange) {
        self.with_cursor_history(|this| {
            let open = &mut this.docs[idx];
            let (start, end) = selection_range_positions(&open.doc, range);
            open.doc.set_selection(start, end);
        });
        self.ensure_cursor_visible();
    }

    fn apply_selection_chain_result(
        &mut self,
        idx: usize,
        key: PathBuf,
        version: u64,
        mut chain: Vec<LspRange>,
        base: (Position, Position),
        cursor: Position,
        direction: SelectionDirection,
    ) {
        sort_selection_chain(&mut chain);
        if chain.is_empty() {
            self.status_message = Some("No selection range available".into());
            return;
        }
        match direction {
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
                        cursor,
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
                        cursor,
                    });
                    self.status_message = Some("Shrank selection".into());
                } else if base.0 != base.1 {
                    let cursor = self.docs[idx].doc.clamp_pos(cursor);
                    self.with_cursor_history(|this| {
                        this.docs[idx].doc.set_cursor(cursor, false);
                    });
                    self.selection_chain = None;
                    self.ensure_cursor_visible();
                    self.status_message = Some("Shrank selection".into());
                } else {
                    self.status_message = Some("No smaller selection".into());
                }
            }
        }
    }

    fn apply_local_selection_fallback(
        &mut self,
        idx: usize,
        key: PathBuf,
        version: u64,
        base: (Position, Position),
        cursor: Position,
        direction: SelectionDirection,
    ) {
        let chain = local_selection_chain(&self.docs[idx].doc, cursor);
        self.apply_selection_chain_result(idx, key, version, chain, base, cursor, direction);
    }

    pub(super) fn expand_selection_range(&mut self, cx: &mut Context<Self>) {
        self.step_selection_range(SelectionDirection::Expand, cx);
    }

    pub(super) fn shrink_selection_range(&mut self, cx: &mut Context<Self>) {
        self.step_selection_range(SelectionDirection::Shrink, cx);
    }

    fn step_selection_range(&mut self, direction: SelectionDirection, cx: &mut Context<Self>) {
        self.ensure_lsp_for_active(cx);
        let Some(idx) = self.active else { return };
        let path = self.docs[idx].doc.path.clone();
        let version = self.docs[idx].doc.version;
        let key = path
            .as_deref()
            .map(Self::diag_key)
            .unwrap_or_default();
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
        // No usable chain: ask the provider at the current cursor when one is
        // available, otherwise fall back to VS Code's local word/bracket
        // smart-select ranges.
        let cursor = self.docs[idx].doc.cursor();
        let lang = self.docs[idx].doc.language;
        self.selection_chain = None;
        if let Some(path) = path.as_ref() {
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
            let pending = SelectionPendingState {
                path_key: key.clone(),
                version,
                pos: lsp_pos,
                direction,
                base,
                cursor,
            };
            if let Some(client) = self.lsp_clients.get(&lang).cloned() {
                self.selection_pending = Some(pending);
                client.request(
                    "textDocument/selectionRange",
                    json!({
                        "textDocument": { "uri": uri_from_path(path) },
                        "positions": [{ "line": lsp_pos.line, "character": lsp_pos.character }],
                    }),
                    tag,
                );
                return;
            }
            self.selection_pending = Some(pending);
            let context = json!({
                "positions": [{ "line": lsp_pos.line, "character": lsp_pos.character }],
            });
            if self.send_ext_language_request(
                "selectionRange",
                path,
                lang.lsp_id().unwrap_or("plaintext"),
                lsp_pos.line,
                lsp_pos.character,
                None,
                context,
                tag,
            ) {
                return;
            }
            self.selection_pending = None;
        }
        self.apply_local_selection_fallback(idx, key, version, base, cursor, direction);
        self.ensure_cursor_visible();
        cx.notify();
    }

    fn active_path_matches(&self, path: &Path) -> bool {
        self.active_doc()
            .and_then(|o| o.doc.path.as_deref())
            .is_some_and(|p| Self::same_path(p, path))
    }

    fn active_doc_version_matches(&self, path: &Path, version: u64) -> bool {
        let Some(open) = self.active_doc() else {
            return false;
        };
        if open.doc.version != version {
            return false;
        }
        open.doc
            .path
            .as_deref()
            .is_some_and(|p| Self::same_path(p, path))
    }

    fn active_signature_help_is_current(
        &self,
        path: &Path,
        pos: Position,
        version: u64,
    ) -> bool {
        let Some(open) = self.active_doc() else {
            return false;
        };
        let path_matches = open
            .doc
            .path
            .as_deref()
            .is_some_and(|p| Self::same_path(p, path));
        !signature_help_response_is_stale(
            path_matches,
            version,
            open.doc.version,
            pos,
            open.doc.cursor(),
        )
    }

    fn doc_idx_current_version(&self, path: &Path, version: u64) -> Option<usize> {
        if let Some(idx) = self.docs.iter().position(|o| {
            o.doc.version == version && o.doc.path.as_deref() == Some(path)
        }) {
            return Some(idx);
        }
        let key = Self::diag_key(path);
        self.docs.iter().position(|o| {
            o.doc.version == version
                && o.doc
                    .path
                    .as_ref()
                    .is_some_and(|p| Self::diag_key(p) == key)
        })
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
        self.ensure_lsp_for_active(cx);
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
        let version = self
            .docs
            .iter()
            .find(|o| {
                o.doc
                    .path
                    .as_ref()
                    .is_some_and(|p| Self::diag_key(p) == Self::diag_key(&path))
            })
            .map(|o| o.doc.version)
            .unwrap_or(0);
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
                    version,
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
                version,
            },
        ) {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn close_hierarchy(&mut self) {
        self.hierarchy = None;
        self.hierarchy_pending = None;
        self.hierarchy_generation = self.hierarchy_generation.wrapping_add(1);
    }

    pub(super) fn lsp_show_call_hierarchy(
        &mut self,
        direction: HierarchyDirection,
        cx: &mut Context<Self>,
    ) {
        self.lsp_show_hierarchy(HierarchyKind::Call, direction, cx);
    }

    pub(super) fn lsp_show_type_hierarchy(
        &mut self,
        direction: HierarchyDirection,
        cx: &mut Context<Self>,
    ) {
        self.lsp_show_hierarchy(HierarchyKind::Type, direction, cx);
    }

    fn lsp_show_hierarchy(
        &mut self,
        kind: HierarchyKind,
        direction: HierarchyDirection,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = self.hierarchy.as_ref() {
            if state.kind == kind {
                if state.direction == direction {
                    let mode = kind.mode();
                    self.open_palette(mode);
                    cx.notify();
                    return;
                }
                let item = state.current.clone();
                let lang = state.lang;
                self.request_hierarchy_relations(kind, direction, lang, item, cx);
                return;
            }
        }
        self.prepare_hierarchy_at_cursor(kind, direction, cx);
    }

    fn prepare_hierarchy_at_cursor(
        &mut self,
        kind: HierarchyKind,
        direction: HierarchyDirection,
        cx: &mut Context<Self>,
    ) {
        self.ensure_lsp_for_active(cx);
        if self.reject_no_lsp_target() {
            return;
        }
        let Some((idx, path, lang, pos)) = self.active_doc_lsp_target() else {
            return;
        };
        let version = self.docs[idx].doc.version;
        let lsp_pos = Self::resolved_lsp_position(&self.docs[idx], pos);
        let Some(client) = self.lsp_clients.get(&lang).cloned() else {
            self.status_message = Some(format!("No language server for {}", lang.name()));
            return;
        };
        let supported = match kind {
            HierarchyKind::Call => client.capabilities().call_hierarchy,
            HierarchyKind::Type => client.capabilities().type_hierarchy,
        };
        if !supported {
            self.status_message = Some(format!(
                "Language server does not support {} hierarchy",
                kind.noun()
            ));
            return;
        }
        self.close_hierarchy();
        let generation = self.hierarchy_generation;
        self.hierarchy_pending = Some(HierarchyPending {
            kind,
            direction,
            lang,
            path: path.clone(),
            version,
            generation,
            stage: HierarchyStage::Prepare,
        });
        let (method, tag) = match kind {
            HierarchyKind::Call => (
                "textDocument/prepareCallHierarchy",
                LspRequestTag::PrepareCallHierarchy {
                    path: path.clone(),
                    version,
                    generation,
                },
            ),
            HierarchyKind::Type => (
                "textDocument/prepareTypeHierarchy",
                LspRequestTag::PrepareTypeHierarchy {
                    path: path.clone(),
                    version,
                    generation,
                },
            ),
        };
        client.request(
            method,
            json!({
                "textDocument": { "uri": uri_from_path(&path) },
                "position": { "line": lsp_pos.line, "character": lsp_pos.character },
            }),
            tag,
        );
        self.status_message = Some(format!("Preparing {} hierarchy...", kind.noun()));
        cx.notify();
    }

    fn request_hierarchy_relations(
        &mut self,
        kind: HierarchyKind,
        direction: HierarchyDirection,
        lang: Language,
        item: HierarchyItem,
        cx: &mut Context<Self>,
    ) {
        self.hierarchy_generation = self.hierarchy_generation.wrapping_add(1);
        let generation = self.hierarchy_generation;
        if let Some(state) = self.hierarchy.as_mut() {
            state.kind = kind;
            state.direction = direction;
            state.lang = lang;
            state.current = item.clone();
            state.relations.clear();
        }
        self.send_hierarchy_relations(kind, direction, lang, &item, generation, cx);
    }

    fn send_hierarchy_relations(
        &mut self,
        kind: HierarchyKind,
        direction: HierarchyDirection,
        lang: Language,
        item: &HierarchyItem,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.lsp_clients.get(&lang).cloned() else {
            self.hierarchy_pending = None;
            self.status_message = Some(format!("No language server for {}", lang.name()));
            return;
        };
        let (method, tag) = match direction {
            HierarchyDirection::Incoming => (
                "callHierarchy/incomingCalls",
                LspRequestTag::CallHierarchyIncoming { generation },
            ),
            HierarchyDirection::Outgoing => (
                "callHierarchy/outgoingCalls",
                LspRequestTag::CallHierarchyOutgoing { generation },
            ),
            HierarchyDirection::Supertypes => (
                "typeHierarchy/supertypes",
                LspRequestTag::TypeHierarchySupertypes { generation },
            ),
            HierarchyDirection::Subtypes => (
                "typeHierarchy/subtypes",
                LspRequestTag::TypeHierarchySubtypes { generation },
            ),
        };
        self.hierarchy_pending = Some(HierarchyPending {
            kind,
            direction,
            lang,
            path: item.path.clone().unwrap_or_default(),
            version: 0,
            generation,
            stage: HierarchyStage::Relations,
        });
        client.request(method, json!({ "item": item.raw }), tag);
        self.status_message = Some(format!(
            "Loading {} for {}...",
            direction.label(),
            item.name
        ));
        cx.notify();
    }

    fn apply_hierarchy_prepared(
        &mut self,
        kind: HierarchyKind,
        path: PathBuf,
        version: u64,
        generation: u64,
        result: Result<serde_json::Value, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.hierarchy_generation {
            return;
        }
        let Some(pending) = self.hierarchy_pending.clone() else {
            return;
        };
        if pending.stage != HierarchyStage::Prepare
            || pending.generation != generation
            || pending.kind != kind
            || pending.version != version
            || !Self::same_path(&pending.path, &path)
        {
            return;
        }
        self.hierarchy_pending = None;
        if !self.active_doc_version_matches(&path, version) {
            return;
        }
        let title = if kind == HierarchyKind::Call { "Call" } else { "Type" };
        let items = match result {
            Ok(value) => match kind {
                HierarchyKind::Call => parse_call_hierarchy_items(&value),
                HierarchyKind::Type => parse_type_hierarchy_items(&value),
            },
            Err(error) => {
                self.status_message = Some(format!("{title} hierarchy failed: {error}"));
                return;
            }
        };
        let Some(item) = items.into_iter().next() else {
            self.status_message = Some(format!("No {title} hierarchy item found"));
            return;
        };
        let lang = pending.lang;
        let direction = pending.direction;
        self.hierarchy = Some(HierarchyState {
            kind,
            direction,
            lang,
            current: item.clone(),
            relations: Vec::new(),
            trail: Vec::new(),
        });
        self.send_hierarchy_relations(kind, direction, lang, &item, generation, cx);
    }

    fn apply_hierarchy_relations(
        &mut self,
        kind: HierarchyKind,
        direction: HierarchyDirection,
        generation: u64,
        result: Result<serde_json::Value, String>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.hierarchy_generation {
            return;
        }
        let Some(pending) = self.hierarchy_pending.clone() else {
            return;
        };
        if pending.stage != HierarchyStage::Relations
            || pending.generation != generation
            || pending.kind != kind
            || pending.direction != direction
        {
            return;
        }
        self.hierarchy_pending = None;
        let title = if kind == HierarchyKind::Call { "Call" } else { "Type" };
        let relations = match result {
            Ok(value) => match direction {
                HierarchyDirection::Incoming => parse_call_hierarchy_incoming(&value),
                HierarchyDirection::Outgoing => parse_call_hierarchy_outgoing(&value),
                HierarchyDirection::Supertypes => parse_type_hierarchy_supertypes(&value),
                HierarchyDirection::Subtypes => parse_type_hierarchy_subtypes(&value),
            },
            Err(error) => {
                self.status_message = Some(format!("{title} hierarchy failed: {error}"));
                return;
            }
        };
        let Some(state) = self.hierarchy.as_mut() else {
            return;
        };
        state.kind = kind;
        state.direction = direction;
        state.relations = relations;
        if state.relations.is_empty() {
            self.status_message = Some(format!(
                "No {} found for {}",
                direction.label(),
                state.current.name
            ));
        } else {
            self.status_message = None;
        }
        let mode = direction.palette_mode();
        self.open_palette(mode);
        cx.notify();
    }

    pub(super) fn hierarchy_navigate(&mut self, relation_idx: usize, cx: &mut Context<Self>) {
        let Some(state) = self.hierarchy.as_ref() else {
            return;
        };
        let Some(relation) = state.relations.get(relation_idx).cloned() else {
            return;
        };
        let trail_entry = HierarchyTrailEntry {
            direction: state.direction,
            lang: state.lang,
            current: state.current.clone(),
            relations: state.relations.clone(),
        };
        let kind = state.kind;
        let direction = state.direction;
        let lang = state.lang;
        if let Some(state) = self.hierarchy.as_mut() {
            state.trail.push(trail_entry);
            state.current = relation.item.clone();
            state.relations.clear();
        }
        self.jump_to_hierarchy_item(&relation.item);
        self.request_hierarchy_relations(kind, direction, lang, relation.item, cx);
    }

    pub(super) fn hierarchy_back(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(state) = self.hierarchy.as_mut() else {
            return false;
        };
        let Some(entry) = state.trail.pop() else {
            return false;
        };
        state.direction = entry.direction;
        state.lang = entry.lang;
        state.current = entry.current;
        state.relations = entry.relations;
        let mode = state.kind.mode();
        let current = state.current.clone();
        self.hierarchy_generation = self.hierarchy_generation.wrapping_add(1);
        self.hierarchy_pending = None;
        self.open_palette(mode);
        self.jump_to_hierarchy_item(&current);
        cx.notify();
        true
    }

    fn jump_to_hierarchy_item(&mut self, item: &HierarchyItem) -> bool {
        let Some(path) = item.path.clone() else {
            self.status_message = Some(format!("{} is not a local file", item.name));
            return false;
        };
        if !self.load_file_checked(&path) {
            return false;
        }
        let Some(idx) = self.active else {
            return false;
        };
        let active_matches = self
            .docs
            .get(idx)
            .and_then(|open| open.doc.path.as_deref())
            .is_some_and(|active_path| Self::same_path(active_path, &path));
        if !active_matches {
            return false;
        }
        let Some((start, end)) =
            lsp_range_to_doc_range(&self.docs[idx].doc, &item.selection)
        else {
            return false;
        };
        self.docs[idx].doc.set_selection(start, end);
        let line = start.line;
        self.docs[idx].scroll_y = (line as f32 * LINE_H - self.geom.vp_h * 0.35).max(0.0);
        self.clamp_scroll();
        self.ensure_cursor_visible();
        self.sync_navigation_location(super::navigation::NavReason::Navigation);
        self.status_message = Some(format!("Hierarchy: {}", item.name));
        true
    }

    pub(super) fn lsp_find_references(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_for_active(cx);
        if self.reject_no_lsp_target() {
            return;
        }
        let Some((path, lang, pos)) = self.active_lsp_target() else {
            return;
        };
        let Some(open) = self.active_doc() else {
            return;
        };
        let version = open.doc.version;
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
                    version,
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
                version,
            },
        );
        if !sent_lsp && !sent_ext {
            self.status_message = Some(format!("No language server for {}", lang.name()));
        }
    }

    pub(super) fn lsp_code_actions(&mut self, cx: &mut Context<Self>) {
        self.ensure_lsp_for_active(cx);
        if self.reject_no_lsp_target() {
            return;
        }
        let Some((path, lang, cursor)) = self.active_lsp_target() else {
            return;
        };
        let Some(open) = self.active_doc() else {
            return;
        };
        let version = open.doc.version;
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
                    version,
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
                version,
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
        if action.edit.is_none() && action.command.is_none() {
            self.request_code_action_resolve(action, cx);
            return;
        }
        self.apply_code_action_entry(action, cx);
    }

    fn request_code_action_resolve(&mut self, action: crate::services::lsp::CodeAction, cx: &mut Context<Self>) {
        let Some(data) = action.data.clone() else {
            self.status_message = Some("Code action has no edit or command".into());
            cx.notify();
            return;
        };
        let Some(open) = self.active_doc() else {
            return;
        };
        let Some(path) = open.doc.path.clone() else {
            return;
        };
        let lang = open.doc.language;
        let version = open.doc.version;
        let Some(client) = self.lsp_clients.get(&lang).cloned() else {
            self.status_message = Some("No language server for code action resolution".into());
            cx.notify();
            return;
        };
        if !client.capabilities().code_action_resolve {
            self.status_message = Some("Language server cannot resolve code actions".into());
            cx.notify();
            return;
        }
        let mut payload = serde_json::Map::new();
        payload.insert("title".into(), json!(action.title));
        if let Some(kind) = action.kind {
            payload.insert("kind".into(), json!(kind));
        }
        if action.is_preferred {
            payload.insert("isPreferred".into(), json!(true));
        }
        payload.insert("data".into(), data);
        client.request(
            "codeAction/resolve",
            serde_json::Value::Object(payload),
            LspRequestTag::CodeActionResolve {
                path,
                version,
            },
        );
        self.status_message = Some(format!("Resolving code action: {}", action.title));
        cx.notify();
    }

    fn apply_code_action_entry(&mut self, action: crate::services::lsp::CodeAction, cx: &mut Context<Self>) {
        let command = action.command.clone();
        let mut edit_status = None;
        let mut edit_scheduled = false;
        if let Some(edit) = &action.edit {
            let prefix = format!("Applied code action: {}", action.title);
            let followup = command
                .clone()
                .map(|(command, arguments)| WorkspaceEditFollowup { command, arguments });
            match self.apply_workspace_edit_async(edit.clone(), prefix.clone(), followup, cx) {
                Ok(()) => edit_scheduled = true,
                Err(error) => edit_status = Some(format!("{prefix} failed: {error}")),
            }
        }
        let mut command_sent = false;
        let mut command_name = None;
        if !edit_scheduled {
            if let Some((command, arguments)) = command {
                command_name = Some(command.clone());
                command_sent = self.dispatch_code_action_command(command, arguments, cx);
            }
        }
        if let Some(status) = edit_status {
            self.status_message = Some(status);
        } else if edit_scheduled {
            self.status_message = Some(format!("Applying code action: {}", action.title));
        } else if let Some(command) = command_name {
            if command_sent {
                self.status_message = Some(format!("Running command: {command}"));
            }
        } else {
            self.status_message = Some("Code action has no edit or command".into());
        }
        cx.notify();
    }

    fn dispatch_code_action_command(
        &mut self,
        command: String,
        arguments: Vec<serde_json::Value>,
        cx: &mut Context<Self>,
    ) -> bool {
        let is_extension_command = self
            .ext_commands
            .iter()
            .any(|contrib| contrib.command == command);
        let language = self.active_doc().map(|open| open.doc.language);
        let has_lsp_client = language.is_some_and(|lang| self.lsp_clients.contains_key(&lang));
        if is_extension_command || (!has_lsp_client && self.exthost_ready) {
            self.run_extension_command_with_args(&command, arguments, cx);
            true
        } else {
            self.send_lsp_command(command, arguments)
        }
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

    /// Validate and apply a parsed WorkspaceEdit. Disk reads/writes and file
    /// operations run on a worker thread; open documents are updated on the UI
    /// thread when the worker reports back.
    fn apply_workspace_edit_async(
        &mut self,
        edit: WorkspaceEdit,
        prefix: String,
        followup: Option<WorkspaceEditFollowup>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let root_raw = self
            .workspace
            .root
            .clone()
            .ok_or_else(|| "workspace edit requires an open folder".to_string())?;
        validate_workspace_edit_versions(&edit, |path| {
            self.docs.iter().find_map(|open| {
                open.doc
                    .path
                    .as_deref()
                    .filter(|p| Self::same_path(p, path))
                    .map(|_| open.doc.version)
            })
        })?;
        // Snapshot only open documents the edit can touch rather than copying
        // every open buffer into the worker on each code action/rename.
        let (edit_targets, edit_subtrees) =
            workspace_edit_open_paths(&edit, &root_raw);
        let snapshots: Vec<OpenWorkspaceDocSnapshot> = self
            .docs
            .iter()
            .filter_map(|open| {
                let path = open.doc.path.clone()?;
                let key = canonical_path_key(&path);
                if !workspace_edit_references_open_path(&key, &edit_targets, &edit_subtrees) {
                    return None;
                }
                Some(OpenWorkspaceDocSnapshot {
                    path,
                    version: open.doc.version,
                    text: open.doc.text(),
                })
            })
            .collect();
        let generation = self.lsp_workspace_edit_generation;
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        thread::Builder::new()
            .name("bucode-lsp-edit".into())
            .spawn(move || {
                let result = run_lsp_workspace_edit_worker(edit, root_raw.clone(), snapshots);
                sender.send(move |app| {
                    weak.update(app, move |wb, cx| {
                        wb.finish_lsp_workspace_edit(
                            prefix,
                            root_raw,
                            generation,
                            followup,
                            result,
                            cx,
                        );
                    });
                });
            })
            .map_err(|e| format!("cannot start workspace edit worker: {e}"))?;
        Ok(())
    }

    fn finish_lsp_workspace_edit(
        &mut self,
        prefix: String,
        root_raw: PathBuf,
        generation: u64,
        followup: Option<WorkspaceEditFollowup>,
        result: Result<LspWorkspaceEditOutcome, String>,
        cx: &mut Context<Self>,
    ) {
        if self.lsp_workspace_edit_generation != generation
            || self.workspace.root.as_deref() != Some(root_raw.as_path())
        {
            return;
        }
        let mut edit_status = None;
        let mut stats_out = None;
        match result {
            Ok(outcome) => {
                let mut stats = outcome.stats;
                let mut open_changed = false;
                for effect in &outcome.effects {
                    match effect {
                        FileOpEffect::Create { path, outcome } => match outcome {
                            CreateOutcome::Created => {
                                emit_extension_fs_event(&self.exthost, "create", path);
                            }
                            CreateOutcome::Overwritten => {
                                emit_extension_fs_event(&self.exthost, "change", path);
                            }
                            CreateOutcome::Skipped => {}
                        },
                        FileOpEffect::Delete { path, existed } => {
                            if *existed {
                                emit_extension_fs_event(&self.exthost, "delete", path);
                                self.close_open_docs_under_path(path);
                            }
                        }
                        FileOpEffect::Rename {
                            old_path,
                            new_path,
                            replaced,
                        } => {
                            if *replaced {
                                emit_extension_fs_event(&self.exthost, "delete", new_path);
                                self.close_open_docs_under_path(new_path);
                            }
                            emit_extension_fs_event(&self.exthost, "delete", old_path);
                            self.rename_open_docs_under_path(old_path, new_path);
                            emit_extension_fs_event(&self.exthost, "create", new_path);
                        }
                    }
                }
                for path in &outcome.disk_changes {
                    emit_extension_fs_event(&self.exthost, "change", path);
                }
                for plan in outcome.open_edits {
                    let Some(idx) = self.docs.iter().position(|open| {
                        open.doc
                            .path
                            .as_ref()
                            .is_some_and(|p| canonical_path_key(p) == plan.path)
                    }) else {
                        stats.errors.push(format!(
                            "document closed during workspace edit: {}",
                            plan.path.display()
                        ));
                        continue;
                    };
                    if self.docs[idx].doc.version != plan.version {
                        stats.errors.push(format!(
                            "document changed during workspace edit: {}",
                            plan.path.display()
                        ));
                        continue;
                    }
                    let edit_count = plan.edits.len();
                    for (start, end, replacement) in plan.edits {
                        self.docs[idx].doc.apply_edit(start, end, &replacement);
                    }
                    self.docs[idx].clear_cursor_history();
                    self.docs[idx].refresh_max_line_cols();
                    stats.files += 1;
                    stats.edits += edit_count;
                    open_changed = true;
                }
                if open_changed {
                    self.ensure_cursor_visible();
                }
                self.lsp_sync_changes();
                self.sync_exthost_documents();
                stats_out = Some(stats);
            }
            Err(error) => {
                edit_status = Some(format!("{prefix} failed: {error}"));
            }
        }
        if let Some(followup) = followup {
            let _ = self.dispatch_code_action_command(followup.command, followup.arguments, cx);
        }
        if let Some(stats) = stats_out {
            edit_status = Some(Self::format_workspace_edit_status(&prefix, &stats));
        }
        if let Some(status) = edit_status {
            self.status_message = Some(status);
        }
        cx.notify();
    }

    fn apply_completion_response(
        &mut self,
        path: PathBuf,
        pos: Position,
        version: u64,
        auto: bool,
        is_incomplete: bool,
        items: Vec<CompletionItem>,
    ) {
        let key = Self::diag_key(&path);
        let Some(idx) = self.active else { return };
        let (path_matches, cur_version, cur_cursor) = {
            let open = &self.docs[idx];
            (
                open.doc
                    .path
                    .as_ref()
                    .is_some_and(|p| Self::diag_key(p) == key),
                open.doc.version,
                open.doc.cursor(),
            )
        };
        if completion_response_is_stale(path_matches, version, cur_version, pos, cur_cursor) {
            return;
        }
        if items.is_empty() {
            if auto {
                if self.completion.as_ref().is_some_and(|c| {
                    c.auto && Self::diag_key(&c.path) == key && c.pos == pos
                }) {
                    self.completion = None;
                }
                self.auto_completion_pending = false;
                self.completion_refresh_pending = false;
                return;
            }
            let existing_matching = self
                .completion
                .as_ref()
                .is_some_and(|c| Self::diag_key(&c.path) == key && c.pos == pos);
            if !existing_matching {
                self.status_message = Some("No suggestions".into());
            }
            return;
        }
        if auto && self.completion.as_ref().is_some_and(|c| !c.auto) {
            return;
        }
        let line_text = self.docs[idx].doc.line(cur_cursor.line).into_owned();
        let prefix_start_col = completion_prefix_start(&line_text, cur_cursor.col);
        let prefix_start = Position::new(cur_cursor.line, prefix_start_col);
        let auto_query = completion_prefix_query(&line_text, prefix_start_col, cur_cursor.col);
        if auto && auto_query.is_none() {
            if self.completion.as_ref().is_some_and(|c| {
                c.auto && Self::diag_key(&c.path) == key && c.pos == pos
            }) {
                self.completion = None;
            }
            return;
        }
        self.completion_generation = self.completion_generation.wrapping_add(1);
        let popup_id = self.completion_generation;
        let same_popup = self.completion.as_ref().is_some_and(|c| {
            c.auto == auto && Self::diag_key(&c.path) == key && c.pos == pos
        });
        if same_popup {
            if let Some(state) = self.completion.as_mut() {
                let mut seen: std::collections::HashSet<(String, String, String)> = state
                    .items
                    .iter()
                    .map(|it| (it.label.clone(), it.detail.clone(), it.insert_text.clone()))
                    .collect();
                for item in items {
                    if state.items.len() >= MAX_COMPLETION_ITEMS {
                        break;
                    }
                    if seen.insert((
                        item.label.clone(),
                        item.detail.clone(),
                        item.insert_text.clone(),
                    )) {
                        state.filter_text_lower
                            .push(item.filter_text.to_lowercase());
                        state.items.push(item);
                    }
                }
                state.id = popup_id;
                for item in &mut state.items {
                    item.resolve_pending = false;
                }
                state.version = version;
                state.is_incomplete = is_incomplete;
                if state.auto {
                    state.prefix_start = prefix_start;
                    state.pos = cur_cursor;
                    if let Some(query) = auto_query {
                        state.query = query;
                    }
                }
                Self::refilter_completion(state);
            }
            if auto {
                self.auto_completion_pending = false;
            }
            return;
        }
        let mut seen = std::collections::HashSet::new();
        let mut deduped = Vec::with_capacity(items.len().min(MAX_COMPLETION_ITEMS));
        for item in items {
            if deduped.len() >= MAX_COMPLETION_ITEMS {
                break;
            }
            if seen.insert((item.label.clone(), item.insert_text.clone())) {
                deduped.push(item);
            }
        }
        let query = if auto {
            auto_query.unwrap_or_default()
        } else {
            String::new()
        };
        let filter_text_lower = deduped
            .iter()
            .map(|item| item.filter_text.to_lowercase())
            .collect();
        let mut state = CompletionState {
            id: popup_id,
            items: deduped,
            filter_text_lower,
            filtered: Vec::new(),
            selected: 0,
            query,
            prefix_start,
            pos: cur_cursor,
            path,
            auto,
            version,
            is_incomplete,
        };
        Self::refilter_completion(&mut state);
        self.completion = Some(state);
        if auto {
            self.auto_completion_pending = false;
        }
    }

    fn hover_response_is_current(&self, path: &Path, pos: Position, version: u64) -> bool {
        let Some(idx) = self.active else { return false };
        let Some(open) = self.docs.get(idx) else {
            return false;
        };
        let path_ok = open
            .doc
            .path
            .as_deref()
            .is_some_and(|p| Self::same_path(p, path));
        if !path_ok || open.doc.version != version {
            return false;
        }
        self.hover_requested.as_ref().is_some_and(|(rp, rpos)| {
            *rpos == pos && Self::same_path(rp, path)
        })
    }

    fn apply_hover_text(&mut self, path: PathBuf, pos: Position, version: u64, text: Option<String>) {
        if !self.hover_response_is_current(&path, pos, version) {
            return;
        }
        match text {
            Some(text) => {
                self.hover = Some(HoverState {
                    text,
                    pos,
                    path,
                    version,
                });
            }
            None => {
                if self.hover.is_none() {
                    self.status_message = Some("No hover information".into());
                }
            }
        }
    }

    fn apply_definition_locations(&mut self, locations: Vec<LspLocation>) {
        self.with_cursor_history(|this| this.apply_definition_locations_inner(locations));
    }

    fn apply_definition_locations_inner(&mut self, locations: Vec<LspLocation>) {
        let Some(loc) = locations.first() else {
            self.status_message = Some("No definition found".into());
            return;
        };
        let target = loc.path.clone();
        let line = loc.range.start.line as usize;
        let utf16 = loc.range.start.character;
        if !self.load_file_checked(&target) {
            return;
        }
        let Some(idx) = self.active else {
            return;
        };
        let active_matches = self
            .docs
            .get(idx)
            .and_then(|open| open.doc.path.as_deref())
            .is_some_and(|path| Self::same_path(path, &target));
        if !active_matches {
            return;
        }
        let line_count = self.docs[idx].doc.line_count();
        let line = line.min(line_count.saturating_sub(1));
        let line_text = self.docs[idx].doc.line(line).into_owned();
        let col = char_col_from_utf16(&line_text, utf16);
        self.docs[idx].doc.set_cursor(Position::new(line, col), false);
        self.docs[idx].scroll_y =
            (line as f32 * LINE_H - self.geom.vp_h * 0.35).max(0.0);
        self.clamp_scroll();
        self.ensure_cursor_visible();
        self.sync_navigation_location(super::navigation::NavReason::Navigation);
        self.status_message = Some(format!(
            "Definition: {}:{}",
            self.docs[idx].doc.name(),
            line + 1
        ));
    }

    fn show_reference_locations(&mut self, path: &Path, locations: Vec<LspLocation>) {
        if !self.active_path_matches(path) {
            return;
        }
        if locations.is_empty() {
            self.references.clear();
            self.line_preview_cache.clear();
            self.status_message = Some("No references found".into());
            return;
        }
        self.references = locations;
        self.line_preview_cache.clear();
        self.open_palette(super::PaletteMode::References);
    }

    fn finish_formatting(
        &mut self,
        path: &Path,
        version: u64,
        edits: Vec<TextEdit>,
        save_after: bool,
    ) {
        if !edits.is_empty() && self.doc_idx_current_version(path, version).is_some() {
            self.apply_formatting_edits(path, version, &edits, "Formatted document");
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
            ExtLanguagePending::Completion {
                path,
                pos,
                version,
                auto,
            } => {
                let (items, is_incomplete) = if result.is_null() {
                    (Vec::new(), false)
                } else {
                    parse_completion_list(&result)
                };
                self.apply_completion_response(path, pos, version, auto, is_incomplete, items);
            }
            ExtLanguagePending::Hover {
                path,
                pos,
                version,
            } => {
                let text = parse_hover(&result);
                self.apply_hover_text(path, pos, version, text);
            }
            ExtLanguagePending::Definition {
                path,
                pos: _,
                version,
            } => {
                if !self.active_doc_version_matches(&path, version) {
                    return;
                }
                let locations = parse_locations(&result);
                self.apply_definition_locations(locations);
            }
            ExtLanguagePending::References { path, version, .. } => {
                if !self.active_doc_version_matches(&path, version) {
                    return;
                }
                let locations = parse_locations(&result);
                self.show_reference_locations(&path, locations);
            }
            ExtLanguagePending::DocumentSymbol { path, version } => {
                if !self.active_doc_version_matches(&path, version) {
                    return;
                }
                let uri = uri_from_path(&path).to_string();
                let symbols = parse_symbols(&result, Some(&uri));
                if symbols.is_empty() {
                    self.status_message = Some("No symbols found".into());
                    return;
                }
                self.symbols = symbols;
                self.open_palette(super::PaletteMode::Symbols);
            }
            ExtLanguagePending::Formatting {
                path,
                save_after,
                version,
            } => {
                let edits = parse_text_edits(&result);
                self.finish_formatting(&path, version, edits, save_after);
            }
            ExtLanguagePending::FormattingRange { path, version } => {
                if self.doc_idx_current_version(&path, version).is_none() {
                    return;
                }
                let edits = parse_text_edits(&result);
                if !edits.is_empty() {
                    self.apply_formatting_edits(&path, version, &edits, "Formatted selection");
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
                self.docs[idx].set_semantic_tokens(version, tokens);
            }
            ExtLanguagePending::SignatureHelp {
                path,
                pos,
                version,
            } => {
                if !self.active_signature_help_is_current(&path, pos, version) {
                    return;
                }
                if result.is_null() {
                    if self.signature_help.as_ref().is_some_and(|s| {
                        Self::same_path(&s.path, &path) && s.pos == pos
                    }) {
                        self.signature_help = None;
                    }
                    return;
                }
                let Some(data) = parse_signature_help(&result) else {
                    if self.signature_help.as_ref().is_some_and(|s| {
                        Self::same_path(&s.path, &path) && s.pos == pos
                    }) {
                        self.signature_help = None;
                    }
                    return;
                };
                self.signature_help = Some(signature_help_state(data, pos, path));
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
                self.docs[idx].set_inlay_hints(version, hints);
                if self.active == Some(idx) {
                    self.refresh_active_wrap();
                }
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
                self.docs[idx].set_code_lenses(version, lenses);
            }
        }
    }

    fn request_unresolved_code_lenses(
        &mut self,
        idx: usize,
        version: u64,
        path: &Path,
        cx: &mut Context<Self>,
    ) {
        let lang = self.docs[idx].doc.language;
        let Some(client) = self.lsp_clients.get(&lang).cloned() else {
            return;
        };
        if !client.capabilities().code_lens_resolve {
            return;
        }
        let Some((cached_version, lenses)) = self.docs[idx].code_lenses.as_ref() else {
            return;
        };
        if *cached_version != version {
            return;
        }
        let pending: Vec<(usize, serde_json::Value)> = lenses
            .iter()
            .enumerate()
            .filter(|(_, lens)| lens.command.is_empty())
            .filter_map(|(index, lens)| {
                let data = lens.data.clone()?;
                let start_text = self.docs[idx].doc.line(lens.line);
                let end_text = self
                    .docs[idx]
                    .doc
                    .line(lens.end_line.min(self.docs[idx].doc.line_count().saturating_sub(1)));
                Some((
                    index,
                    json!({
                        "range": {
                            "start": {
                                "line": lens.line,
                                "character": utf16_col(&start_text, lens.col),
                            },
                            "end": {
                                "line": lens.end_line,
                                "character": utf16_col(&end_text, lens.end_col),
                            },
                        },
                        "data": data,
                    }),
                ))
            })
            .take(MAX_CODE_LENS_RESOLVES)
            .collect();
        for (index, payload) in pending {
            client.request(
                "codeLens/resolve",
                payload,
                LspRequestTag::CodeLensResolve {
                    path: path.to_path_buf(),
                    version,
                    index,
                },
            );
        }
        if !self.docs[idx]
            .code_lenses
            .as_ref()
            .is_some_and(|(_, lenses)| lenses.iter().all(|lens| !lens.command.is_empty()))
        {
            cx.notify();
        }
    }

    pub(super) fn activate_inlay_hint(
        &mut self,
        line: usize,
        line_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(idx) = self.active else {
            return;
        };
        let version = self.docs[idx].doc.version;
        let Some((cached_version, hints)) = self.docs[idx].inlay_hints.as_ref() else {
            return;
        };
        if *cached_version != version {
            return;
        }
        let hint = hints
            .iter()
            .filter(|hint| hint.line == line)
            .nth(line_idx)
            .cloned();
        let Some(hint) = hint else {
            return;
        };
        if !hint.text_edits.is_empty() {
            self.apply_inlay_hint_edits(idx, version, &hint.text_edits, &hint.label);
        }
        if let Some((command, arguments)) = hint.command.clone() {
            self.execute_code_lens_command(&command, arguments, window, cx);
        } else if hint.text_edits.is_empty() && hint.data.is_some() {
            self.request_inlay_hint_resolve(idx, hint, cx);
        }
    }

    fn apply_inlay_hint_edits(
        &mut self,
        idx: usize,
        version: u64,
        edits: &[TextEdit],
        label: &str,
    ) {
        if self.docs.get(idx).is_none_or(|open| open.doc.version != version) {
            return;
        }
        apply_edits_to_doc(&mut self.docs[idx].doc, edits);
        self.docs[idx].clear_cursor_history();
        self.docs[idx].refresh_max_line_cols();
        let clamped = self.docs[idx].doc.clamp_pos(self.docs[idx].doc.cursor());
        self.docs[idx].doc.set_cursor(clamped, false);
        self.ensure_cursor_visible();
        self.status_message = Some(format!("Applied inlay hint: {label}"));
    }

    fn request_inlay_hint_resolve(
        &mut self,
        idx: usize,
        hint: InlayHintSpan,
        cx: &mut Context<Self>,
    ) {
        let Some(data) = hint.data.clone() else {
            return;
        };
        let Some(path) = self.docs[idx].doc.path.clone() else {
            return;
        };
        let lang = self.docs[idx].doc.language;
        let version = self.docs[idx].doc.version;
        let Some(client) = self.lsp_clients.get(&lang).cloned() else {
            self.status_message = Some("No language server for inlay hint resolution".into());
            cx.notify();
            return;
        };
        if !client.capabilities().inlay_hint_resolve {
            self.status_message = Some("Language server cannot resolve inlay hints".into());
            cx.notify();
            return;
        }
        let line_text = self.docs[idx].doc.line(hint.line);
        let character = utf16_col(&line_text, hint.col);
        let mut payload = serde_json::Map::new();
        payload.insert(
            "position".into(),
            json!({ "line": hint.line, "character": character }),
        );
        payload.insert("label".into(), json!(hint.label));
        if let Some(kind) = hint.kind {
            payload.insert("kind".into(), json!(kind));
        }
        if hint.padding_left {
            payload.insert("paddingLeft".into(), json!(true));
        }
        if hint.padding_right {
            payload.insert("paddingRight".into(), json!(true));
        }
        payload.insert("data".into(), data);
        client.request(
            "inlayHint/resolve",
            serde_json::Value::Object(payload),
            LspRequestTag::InlayHintResolve { path, version },
        );
        self.status_message = Some(format!("Resolving inlay hint: {}", hint.label));
        cx.notify();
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
            self.dispatch_code_action_command(command.to_string(), arguments, cx);
        }
    }

    pub(super) fn on_lsp_response(
        &mut self,
        tag: LspRequestTag,
        result: Result<serde_json::Value, String>,
        cx: &mut Context<Self>,
    ) {
        match tag {
            LspRequestTag::Completion {
                path,
                pos,
                version,
                auto,
            } => {
                let (items, is_incomplete) = match result {
                    Ok(value) => parse_completion_list(&value),
                    Err(_) => {
                        if !auto && self.active_path_matches(&path) {
                            self.status_message = Some("Completion request failed".into());
                        }
                        return;
                    }
                };
                self.apply_completion_response(path, pos, version, auto, is_incomplete, items);
            }
            LspRequestTag::CompletionResolve {
                path,
                version,
                state_id,
                item_index,
                label,
            } => {
                let current = self
                    .completion
                    .as_ref()
                    .is_some_and(|state| {
                        state.id == state_id
                            && Self::same_path(&state.path, &path)
                            && state.version == version
                    })
                    && self.active_doc_version_matches(&path, version);
                if !current {
                    return;
                }
                let Some(state) = self.completion.as_mut() else {
                    return;
                };
                let Some(item) = state.items.get_mut(item_index) else {
                    return;
                };
                if item.label != label {
                    return;
                }
                item.resolve_pending = false;
                let Ok(value) = result else {
                    return;
                };
                let Some(resolved) = parse_completion_item(&value) else {
                    return;
                };
                if !resolved.documentation.is_empty() {
                    item.documentation = resolved.documentation;
                }
                if !resolved.detail.is_empty() {
                    item.detail = resolved.detail;
                }
                if !resolved.label_detail.is_empty() {
                    item.label_detail = resolved.label_detail;
                }
                if !resolved.label_description.is_empty() {
                    item.label_description = resolved.label_description;
                }
                if !resolved.additional_text_edits.is_empty() {
                    item.additional_text_edits = resolved.additional_text_edits;
                }
                if resolved.command.is_some() {
                    item.command = resolved.command;
                }
                item.resolved = true;
                cx.notify();
            }
            LspRequestTag::Hover {
                path,
                pos,
                version,
            } => {
                let value = match result {
                    Ok(value) => value,
                    Err(_) => {
                        if self.hover_response_is_current(&path, pos, version) {
                            self.status_message = Some("Hover request failed".into());
                        }
                        return;
                    }
                };
                let text = parse_hover(&value);
                self.apply_hover_text(path, pos, version, text);
            }
            LspRequestTag::SignatureHelp {
                path,
                pos,
                version,
            } => {
                if !self.active_signature_help_is_current(&path, pos, version) {
                    return;
                }
                let Ok(value) = result else {
                    self.status_message = Some("Signature help request failed".into());
                    if self.signature_help.as_ref().is_some_and(|s| {
                        Self::same_path(&s.path, &path) && s.pos == pos
                    }) {
                        self.signature_help = None;
                    }
                    return;
                };
                if let Some(help) = parse_signature_help(&value) {
                    self.signature_help = Some(signature_help_state(help, pos, path));
                } else if self.signature_help.as_ref().is_some_and(|s| {
                    Self::same_path(&s.path, &path) && s.pos == pos
                }) {
                    self.signature_help = None;
                }
            }
            LspRequestTag::Definition {
                path, version, ..
            } => {
                if !self.active_doc_version_matches(&path, version) {
                    return;
                }
                let Ok(value) = result else {
                    self.status_message = Some("Definition request failed".into());
                    return;
                };
                let locations = parse_locations(&value);
                if locations.first().is_none() {
                    self.status_message = Some("No definition found".into());
                    return;
                }
                self.apply_definition_locations(locations);
            }
            LspRequestTag::Formatting {
                path,
                save_after,
                version,
            } => {
                let current = self.doc_idx_current_version(&path, version).is_some();
                let edits = match result {
                    Ok(value) => parse_text_edits(&value),
                    Err(e) => {
                        if current {
                            self.status_message = Some(format!("Formatting failed: {e}"));
                        }
                        Vec::new()
                    }
                };
                self.finish_formatting(&path, version, edits, save_after);
            }
            LspRequestTag::RangeFormatting { path, version } => {
                let current = self.doc_idx_current_version(&path, version).is_some();
                let edits = match result {
                    Ok(value) => parse_text_edits(&value),
                    Err(e) => {
                        if current {
                            self.status_message = Some(format!("Formatting failed: {e}"));
                        }
                        Vec::new()
                    }
                };
                if current && !edits.is_empty() {
                    self.apply_formatting_edits(&path, version, &edits, "Formatted selection");
                }
            }
            LspRequestTag::DocumentSymbol { path, version } => {
                if !self.active_doc_version_matches(&path, version) {
                    return;
                }
                let Ok(value) = result else {
                    self.status_message = Some("Document symbols request failed".into());
                    return;
                };
                let uri = uri_from_path(&path).to_string();
                let syms = parse_symbols(&value, Some(&uri));
                if syms.is_empty() {
                    self.status_message = Some("No symbols found".into());
                    return;
                }
                self.symbols = syms;
                self.open_palette(super::PaletteMode::Symbols);
            }
            LspRequestTag::Rename {
                path,
                new_name,
                version,
                ..
            } => {
                if !self.active_doc_version_matches(&path, version) {
                    return;
                }
                let value = match result {
                    Ok(value) => value,
                    Err(e) => {
                        self.status_message = Some(format!("Rename failed: {e}"));
                        return;
                    }
                };
                let edit = parse_workspace_edit(&value);
                if edit.is_empty() {
                    self.status_message = Some("No rename available".into());
                    return;
                }
                if let Err(error) = self.apply_workspace_edit_async(
                    edit,
                    format!("Renamed symbol to {new_name}"),
                    None,
                    cx,
                ) {
                    self.status_message = Some(format!("Renamed symbol to {new_name} failed: {error}"));
                }
            }
            LspRequestTag::References {
                path, version, ..
            } => {
                if !self.active_doc_version_matches(&path, version) {
                    return;
                }
                let value = match result {
                    Ok(value) => value,
                    Err(e) => {
                        self.status_message = Some(format!("Find references failed: {e}"));
                        return;
                    }
                };
                let locations = parse_locations(&value);
                self.show_reference_locations(&path, locations);
            }
            LspRequestTag::CodeAction {
                path, version, ..
            } => {
                if !self.active_doc_version_matches(&path, version) {
                    return;
                }
                let value = match result {
                    Ok(value) => value,
                    Err(e) => {
                        self.status_message = Some(format!("Code actions failed: {e}"));
                        return;
                    }
                };
                let actions = parse_code_actions(&value);
                if actions.is_empty() {
                    self.status_message = Some("No code actions available".into());
                    return;
                }
                self.code_actions = actions;
                self.open_palette(super::PaletteMode::CodeActions);
            }
            LspRequestTag::CodeActionResolve { path, version } => {
                if !self.active_doc_version_matches(&path, version) {
                    return;
                }
                let value = match result {
                    Ok(value) => value,
                    Err(e) => {
                        self.status_message = Some(format!("Code action resolve failed: {e}"));
                        return;
                    }
                };
                let Some(action) = parse_code_action(&value) else {
                    self.status_message = Some("Resolved code action is empty".into());
                    return;
                };
                if action.edit.is_none() && action.command.is_none() {
                    self.status_message = Some("Resolved code action has no edit or command".into());
                    return;
                }
                self.apply_code_action_entry(action, cx);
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
            LspRequestTag::LinkedEditingRange {
                path,
                version,
                pos,
            } => {
                let value = match result {
                    Ok(value) => value,
                    Err(_) => return,
                };
                let Some(idx) = self.doc_idx_current_version(&path, version) else {
                    return;
                };
                if self.active != Some(idx) {
                    return;
                }
                if self.docs[idx].has_multi_cursor()
                    || self.docs[idx].doc.selected_range().is_some()
                    || self.docs[idx].doc.cursor() != pos
                {
                    return;
                }
                let parsed = parse_linked_editing_ranges(&value);
                let mut ranges = Vec::new();
                if let Some(parsed) = &parsed {
                    for range in &parsed.ranges {
                        let Some(converted) =
                            lsp_range_to_doc_range(&self.docs[idx].doc, range)
                        else {
                            ranges.clear();
                            break;
                        };
                        ranges.push(converted);
                    }
                }
                let reference = ranges
                    .iter()
                    .position(|&(start, end)| start <= pos && pos <= end);
                if let (Some(parsed), Some(reference)) = (parsed, reference) {
                    ranges.rotate_left(reference);
                    if !self.docs[idx]
                        .doc
                        .set_linked_editing(&ranges, parsed.word_pattern.as_deref())
                    {
                        self.docs[idx].doc.clear_linked_editing();
                    }
                } else {
                    self.docs[idx].doc.clear_linked_editing();
                }
                cx.notify();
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
                self.docs[idx].clear_cursor_history();
                self.docs[idx].refresh_max_line_cols();
                let clamped = self.docs[idx].doc.clamp_pos(self.docs[idx].doc.cursor());
                self.docs[idx].doc.set_cursor(clamped, false);
                self.ensure_cursor_visible();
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
                        let pending = self.selection_pending.take().unwrap();
                        if self.active_path_matches(&path) {
                            if let Some(idx) = self
                                .docs
                                .iter()
                                .position(|o| {
                                    o.doc
                                        .path
                                        .as_ref()
                                        .is_some_and(|p| Self::diag_key(p) == key)
                                })
                            {
                                if self.docs[idx].doc.version == version {
                                    self.apply_local_selection_fallback(
                                        idx,
                                        key,
                                        version,
                                        pending.base,
                                        pending.cursor,
                                        pending.direction,
                                    );
                                }
                            }
                        }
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
                let chain = chains.drain(..).next().unwrap_or_default();
                if chain.is_empty() {
                    self.apply_local_selection_fallback(
                        idx,
                        key,
                        version,
                        pending.base,
                        pending.cursor,
                        pending.direction,
                    );
                } else {
                    self.apply_selection_chain_result(
                        idx,
                        key,
                        version,
                        chain,
                        pending.base,
                        pending.cursor,
                        pending.direction,
                    );
                }
            }
            LspRequestTag::WorkspaceSymbol { generation, .. } => {
                if generation != self.workspace_symbol_generation {
                    return;
                }
                if let Ok(value) = result {
                    let syms = parse_symbols(&value, None);
                    self.workspace_symbol_results.extend(syms);
                }
                self.workspace_symbol_pending = self.workspace_symbol_pending.saturating_sub(1);
                if self.workspace_symbol_pending > 0 {
                    return;
                }
                let syms = std::mem::take(&mut self.workspace_symbol_results);
                if syms.is_empty() {
                    self.status_message = Some("No workspace symbols found".into());
                    return;
                }
                self.symbols = syms;
                self.open_palette(super::PaletteMode::Symbols);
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
                self.docs[idx].clear_cursor_history();
                self.docs[idx].refresh_max_line_cols();
                self.ensure_cursor_visible();
                self.status_message = Some(format!("Color applied: {}", first.label));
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
                let ranges = parse_folding_ranges(&value, line_count);
                self.docs[idx].provider_fold_ranges = ranges;
                self.docs[idx].provider_fold_ranges_version = Some(version);
                self.docs[idx].fold_ranges_version = None;
                self.docs[idx].wrap_key = None;
                if self.active == Some(idx) {
                    self.refresh_active_wrap();
                }
            }
            LspRequestTag::SemanticTokens { path, version } => {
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
                let lang = self.docs[idx].doc.language;
                let Some(caps) = self
                    .lsp_clients
                    .get(&lang)
                    .map(|client| client.capabilities().semantic_tokens)
                else {
                    return;
                };
                let Some(raw) = lsp_semantic_token_data(&value) else {
                    return;
                };
                let spans = decode_lsp_semantic_tokens(
                    &raw,
                    &self.docs[idx].doc,
                    &caps.token_types,
                    &caps.token_modifiers,
                );
                let result_id = lsp_semantic_result_id(&value);
                self.docs[idx].set_lsp_semantic_tokens(version, spans, raw, result_id);
            }
            LspRequestTag::SemanticTokensDelta {
                path,
                version,
                previous_result_id,
            } => {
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
                let lang = self.docs[idx].doc.language;
                let Some(caps) = self
                    .lsp_clients
                    .get(&lang)
                    .map(|client| client.capabilities().semantic_tokens)
                else {
                    return;
                };
                // A delta response can still arrive as a full token payload.
                let raw = if let Some(raw) = lsp_semantic_token_data(&value) {
                    raw
                } else if self.docs[idx].semantic_tokens_result_id.as_deref()
                    != Some(previous_result_id.as_str())
                {
                    return;
                } else {
                    let Some(previous) = self.docs[idx].semantic_tokens_raw.as_deref() else {
                        return;
                    };
                    match apply_lsp_semantic_tokens_delta(previous, &value) {
                        Some(raw) => raw,
                        None => {
                            self.docs[idx].semantic_tokens_result_id = None;
                            self.docs[idx].semantic_tokens_raw = None;
                            return;
                        }
                    }
                };
                let spans = decode_lsp_semantic_tokens(
                    &raw,
                    &self.docs[idx].doc,
                    &caps.token_types,
                    &caps.token_modifiers,
                );
                let result_id = lsp_semantic_result_id(&value)
                    .or(Some(previous_result_id));
                self.docs[idx].set_lsp_semantic_tokens(version, spans, raw, result_id);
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
                let hints = parse_inlay_hints(&value, &self.docs[idx].doc);
                self.docs[idx].set_inlay_hints(version, hints);
                if self.active == Some(idx) {
                    self.refresh_active_wrap();
                }
            }
            LspRequestTag::InlayHintResolve { path, version } => {
                let value = match result {
                    Ok(value) => value,
                    Err(error) => {
                        if self.active_doc_version_matches(&path, version) {
                            self.status_message = Some(format!("Inlay hint resolve failed: {error}"));
                        }
                        return;
                    }
                };
                let Some(idx) = self.doc_idx_current_version(&path, version) else {
                    return;
                };
                let Some(hint) = parse_inlay_hint(&value, &self.docs[idx].doc) else {
                    self.status_message = Some("Resolved inlay hint is empty".into());
                    return;
                };
                if !hint.text_edits.is_empty() {
                    self.apply_inlay_hint_edits(idx, version, &hint.text_edits, &hint.label);
                }
                if let Some((command, arguments)) = hint.command {
                    self.dispatch_code_action_command(command, arguments, cx);
                } else if hint.text_edits.is_empty() {
                    self.status_message = Some("Resolved inlay hint has no edit or command".into());
                }
            }
            LspRequestTag::CodeLenses { path, version } => {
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
                let lenses = parse_code_lenses(&value, &self.docs[idx].doc);
                self.docs[idx].set_code_lenses(version, lenses);
                self.request_unresolved_code_lenses(idx, version, &path, cx);
            }
            LspRequestTag::CodeLensResolve {
                path,
                version,
                index,
            } => {
                let value = match result {
                    Ok(value) => value,
                    Err(error) => {
                        if self.active_doc_version_matches(&path, version) {
                            self.status_message = Some(format!("Code lens resolve failed: {error}"));
                        }
                        return;
                    }
                };
                let Some(idx) = self.doc_idx_current_version(&path, version) else {
                    return;
                };
                let Some(resolved) = parse_code_lens(&value, &self.docs[idx].doc) else {
                    return;
                };
                if resolved.command.is_empty() {
                    return;
                }
                if self.docs[idx].replace_code_lens(version, index, resolved) {
                    cx.notify();
                }
            }
            LspRequestTag::PrepareCallHierarchy {
                path,
                version,
                generation,
            } => {
                self.apply_hierarchy_prepared(
                    HierarchyKind::Call,
                    path,
                    version,
                    generation,
                    result,
                    cx,
                );
            }
            LspRequestTag::PrepareTypeHierarchy {
                path,
                version,
                generation,
            } => {
                self.apply_hierarchy_prepared(
                    HierarchyKind::Type,
                    path,
                    version,
                    generation,
                    result,
                    cx,
                );
            }
            LspRequestTag::CallHierarchyIncoming { generation } => {
                self.apply_hierarchy_relations(
                    HierarchyKind::Call,
                    HierarchyDirection::Incoming,
                    generation,
                    result,
                    cx,
                );
            }
            LspRequestTag::CallHierarchyOutgoing { generation } => {
                self.apply_hierarchy_relations(
                    HierarchyKind::Call,
                    HierarchyDirection::Outgoing,
                    generation,
                    result,
                    cx,
                );
            }
            LspRequestTag::TypeHierarchySupertypes { generation } => {
                self.apply_hierarchy_relations(
                    HierarchyKind::Type,
                    HierarchyDirection::Supertypes,
                    generation,
                    result,
                    cx,
                );
            }
            LspRequestTag::TypeHierarchySubtypes { generation } => {
                self.apply_hierarchy_relations(
                    HierarchyKind::Type,
                    HierarchyDirection::Subtypes,
                    generation,
                    result,
                    cx,
                );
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
        version: u64,
        edits: &[crate::services::lsp::TextEdit],
        status: &str,
    ) {
        let Some(idx) = self.doc_idx_current_version(path, version) else {
            return;
        };
        apply_edits_to_doc(&mut self.docs[idx].doc, edits);
        self.docs[idx].clear_cursor_history();
        self.docs[idx].refresh_max_line_cols();
        self.ensure_cursor_visible();
        self.status_message = Some(status.to_string());
    }

    // ---- completion ---------------------------------------------------------

    fn refilter_completion(state: &mut CompletionState) {
        let q = state.query.to_lowercase();
        let items = &state.items;
        let lowers = &state.filter_text_lower;
        state.filtered = items
            .iter()
            .enumerate()
            .filter(|(i, item)| {
                if q.is_empty() {
                    return true;
                }
                let hay = lowers
                    .get(*i)
                    .map(String::as_str)
                    .unwrap_or(item.filter_text.as_str());
                hay.starts_with(&q) || hay.contains(&q)
            })
            .map(|(i, _)| i)
            .collect();
        state.selected = state
            .filtered
            .iter()
            .position(|&item_idx| {
                state
                    .items
                    .get(item_idx)
                    .is_some_and(|item| item.preselected)
            })
            .unwrap_or(0);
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
        let path_ok = self.docs[active]
            .doc
            .path
            .as_deref()
            .is_some_and(|p| Self::same_path(p, &state.path));
        if !path_ok || self.docs[active].doc.version != state.version {
            // The document changed after the completion list was computed
            // (reload, format, workspace edit); applying its range would edit
            // the wrong text.
            self.completion = None;
            return;
        }
        let has_selection = self.docs[active]
            .doc
            .selected_range()
            .is_some_and(|(start, end)| start != end);
        let (main_start, main_end, main_text) = if let Some(edit) = &item.text_edit {
            let range = if has_selection {
                edit.replace_range.as_ref().unwrap_or(&edit.insert_range)
            } else {
                &edit.insert_range
            };
            let Some((start, end)) = lsp_range_to_doc_range(&self.docs[active].doc, range) else {
                self.completion = None;
                return;
            };
            (start, end, edit.new_text.clone())
        } else {
            let doc = &self.docs[active].doc;
            (
                doc.clamp_pos(state.prefix_start),
                doc.clamp_pos(state.pos),
                item.insert_text.clone(),
            )
        };
        let (main_start, main_end) = if main_start <= main_end {
            (main_start, main_end)
        } else {
            (main_end, main_start)
        };
        let path_for_snippet = self.docs[active].doc.path.clone();
        let mut additional: Vec<(Position, Position, String)> = Vec::new();
        {
            let doc = &self.docs[active].doc;
            let main_start_offset = doc.offset_of(main_start);
            let main_end_offset = doc.offset_of(main_end);
            for edit in &item.additional_text_edits {
                let Some((start, end)) = lsp_range_to_doc_range(doc, &edit.range) else {
                    continue;
                };
                let (start, end) = if start <= end { (start, end) } else { (end, start) };
                let start_offset = doc.offset_of(start);
                let end_offset = doc.offset_of(end);
                if ranges_overlap(
                    start_offset,
                    end_offset,
                    main_start_offset,
                    main_end_offset,
                ) {
                    continue;
                }
                if additional.iter().any(|(existing_start, existing_end, _)| {
                    ranges_overlap(
                        start_offset,
                        end_offset,
                        doc.offset_of(*existing_start),
                        doc.offset_of(*existing_end),
                    )
                }) {
                    continue;
                }
                additional.push((start, end, edit.new_text.clone()));
            }
        }
        additional.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let main_start_offset = self.docs[active].doc.offset_of(main_start);
        let main_end_offset = self.docs[active].doc.offset_of(main_end);
        let mut delta = 0isize;
        {
            let doc = &self.docs[active].doc;
            for (start, end, text) in &additional {
                let start_offset = doc.offset_of(*start);
                let end_offset = doc.offset_of(*end);
                if end_offset <= main_start_offset {
                    delta += normalized_char_len(text) as isize
                        - (end_offset.saturating_sub(start_offset)) as isize;
                }
            }
        }
        for (start, end, text) in &additional {
            self.docs[active].doc.apply_edit(*start, *end, text);
        }
        let new_start_offset = (main_start_offset as isize + delta).max(0) as usize;
        let new_end_offset = (main_end_offset as isize + delta).max(0) as usize;
        let new_start = self.docs[active].doc.position_of_offset(new_start_offset);
        let new_end = self.docs[active].doc.position_of_offset(new_end_offset);
        if item.insert_text_format == 2 {
            self.docs[active].doc.insert_snippet_in_range(
                new_start,
                new_end,
                &main_text,
                path_for_snippet.as_deref(),
            );
        } else {
            self.docs[active].doc.apply_edit(new_start, new_end, &main_text);
        }
        self.docs[active].clear_cursor_history();
        self.docs[active].refresh_max_line_cols();
        self.completion = None;
        self.auto_completion_pending = false;
        self.auto_completion_trigger_char = None;
        self.completion_refresh_pending = false;
        self.ensure_cursor_visible();
        self.lsp_sync_changes();
        self.sync_exthost_documents();
        if let Some(command) = item.command {
            let _ = self.dispatch_code_action_command(command.command, command.arguments, cx);
        }
        cx.notify();
    }

    /// If the key event is a single printable character listed as a commit
    /// character for the selected completion item (item list wins over server
    /// `allCommitCharacters`), return its index and character.
    fn completion_commit_char(&self, key_char: Option<&str>) -> Option<(usize, char)> {
        let text = key_char?;
        let mut chars = text.chars();
        let ch = chars.next()?;
        if chars.next().is_some() || ch.is_control() {
            return None;
        }
        let state = self.completion.as_ref()?;
        let item_idx = *state.filtered.get(state.selected)?;
        let item = state.items.get(item_idx)?;
        let matched = if !item.commit_characters.is_empty() {
            item.commit_characters.iter().any(|candidate| candidate == text)
        } else {
            let open = self.active_doc()?;
            let client = self.lsp_clients.get(&open.doc.language)?;
            client.with_completion_capability(|capability| {
                capability
                    .all_commit_characters
                    .iter()
                    .any(|candidate| candidate == text)
            })
        };
        matched.then_some((item_idx, ch))
    }

    fn accept_completion_with_commit_char(
        &mut self,
        item_idx: usize,
        ch: char,
        cx: &mut Context<Self>,
    ) {
        self.accept_completion_at(item_idx, cx);
        let text = ch.to_string();
        self.multi_insert_text(&text);
        self.ensure_cursor_visible();
        self.maybe_trigger_signature_help(&text, cx);
        self.lsp_after_editor_edit(Some(ch), cx);
        cx.notify();
    }

    fn move_completion_selection(&mut self, up: bool) -> bool {
        let Some(state) = self.completion.as_mut() else {
            return false;
        };
        if state.filtered.is_empty() {
            return false;
        }
        if up {
            state.selected = if state.selected == 0 {
                state.filtered.len() - 1
            } else {
                state.selected - 1
            };
        } else {
            state.selected = (state.selected + 1) % state.filtered.len();
        }
        true
    }

    /// Keys for an auto-triggered popup. Printable characters, Backspace,
    /// Space and Return pass through to the editor and sync afterwards in
    /// `lsp_after_editor_edit`; navigation/Tab/Escape are consumed.
    fn auto_completion_key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) -> bool {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        let plain = !mods.control && !mods.alt && !mods.shift;
        if !mods.control && !mods.alt {
            if let Some((item_idx, ch)) =
                self.completion_commit_char(e.keystroke.key_char.as_deref())
            {
                self.accept_completion_with_commit_char(item_idx, ch, cx);
                return true;
            }
        }
        match key {
            "Escape" => {
                self.dismiss_auto_completion();
                cx.notify();
                true
            }
            "Up" | "Prior" | "Page_Up" if plain => {
                self.move_completion_selection(true);
                cx.notify();
                true
            }
            "Down" | "Next" | "Page_Down" if plain => {
                self.move_completion_selection(false);
                cx.notify();
                true
            }
            "Tab" if plain => {
                let item_idx = self
                    .completion
                    .as_ref()
                    .and_then(|s| s.filtered.get(s.selected).copied());
                if let Some(item_idx) = item_idx {
                    self.accept_completion_at(item_idx, cx);
                } else {
                    self.dismiss_auto_completion();
                    cx.notify();
                }
                true
            }
            "Return" | "KP_Enter" if plain => {
                self.dismiss_auto_completion();
                false
            }
            "BackSpace" if plain => false,
            "space" if !mods.control && !mods.alt => {
                self.dismiss_auto_completion();
                false
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            return false;
                        }
                    }
                }
                self.dismiss_auto_completion();
                false
            }
        }
    }

    /// Keys while the completion popup is open. Returns true when consumed.
    pub(super) fn completion_key(
        &mut self,
        e: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.completion.as_ref().is_some_and(|c| c.auto) {
            return self.auto_completion_key(e, cx);
        }
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers.clone();
        if !mods.control && !mods.alt {
            if let Some((item_idx, ch)) =
                self.completion_commit_char(e.keystroke.key_char.as_deref())
            {
                self.accept_completion_with_commit_char(item_idx, ch, cx);
                return true;
            }
        }
        match key {
            "Escape" => {
                self.completion = None;
                self.auto_completion_pending = false;
                self.completion_refresh_pending = false;
                cx.notify();
                true
            }
            "Up" | "Prior" | "Page_Up" => {
                self.move_completion_selection(true);
                cx.notify();
                true
            }
            "Down" | "Next" | "Page_Down" => {
                self.move_completion_selection(false);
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
                    self.auto_completion_pending = false;
                    self.completion_refresh_pending = false;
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
                self.auto_completion_pending = false;
                self.completion_refresh_pending = false;
                false
            }
        }
    }

    fn request_completion_resolve_if_needed(&mut self, item_idx: usize) {
        let Some(state) = self.completion.as_ref() else {
            return;
        };
        let Some(item) = state.items.get(item_idx) else {
            return;
        };
        if item.resolved || item.resolve_pending || item.data.is_none() {
            return;
        }
        let Some(lang) = self
            .docs
            .iter()
            .find(|open| {
                open.doc
                    .path
                    .as_deref()
                    .is_some_and(|p| Self::same_path(p, &state.path))
            })
            .map(|open| open.doc.language)
        else {
            return;
        };
        let Some(client) = self.lsp_clients.get(&lang).cloned() else {
            return;
        };
        if !client.with_completion_capability(|capability| capability.resolve) {
            return;
        }
        let path = state.path.clone();
        let version = state.version;
        let state_id = state.id;
        let label = item.label.clone();
        let payload = completion_item_to_resolve_value(item);
        if let Some(item) = self
            .completion
            .as_mut()
            .and_then(|state| state.items.get_mut(item_idx))
        {
            item.resolve_pending = true;
        }
        client.request(
            "completionItem/resolve",
            payload,
            LspRequestTag::CompletionResolve {
                path,
                version,
                state_id,
                item_index: item_idx,
                label,
            },
        );
    }

    pub(super) fn render_completion_popup(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let selected_item = self.completion.as_ref().and_then(|state| {
            (!state.filtered.is_empty())
                .then(|| {
                    let selected = state.selected.min(state.filtered.len() - 1);
                    state.filtered.get(selected).copied()
                })
                .flatten()
        });
        if let Some(item_idx) = selected_item {
            self.request_completion_resolve_if_needed(item_idx);
        }
        let state = self.completion.as_ref()?;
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
        let doc_lines: &str = if doc_selected {
            state
                .items
                .get(state.filtered[state.selected.min(state.filtered.len() - 1)])
                .map(|it| it.documentation.as_str())
                .unwrap_or("")
        } else {
            ""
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
                let class = match (active_row, item.deprecated) {
                    (true, true) => "completion-row active deprecated",
                    (true, false) => "completion-row active",
                    (false, true) => "completion-row deprecated",
                    (false, false) => "completion-row",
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
                let mut label = span().class("completion-label").child(item.label.clone());
                if !item.label_detail.is_empty() {
                    label = label.child(span().class("completion-label-detail").child(item.label_detail.clone()));
                }
                row = row.child(label);
                let mut detail = item.detail.clone();
                if !item.label_description.is_empty() {
                    if !detail.is_empty() {
                        detail.push(' ');
                    }
                    detail.push_str(&item.label_description);
                }
                if !detail.is_empty() {
                    row = row.child(span().class("completion-detail").child(detail));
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
        let Some(idx) = self.active else {
            self.hover = None;
            return None;
        };
        let valid = self.hover.as_ref().is_some_and(|hover| {
            let open = &self.docs[idx];
            open.doc.version == hover.version
                && open
                    .doc
                    .path
                    .as_deref()
                    .is_some_and(|p| Self::same_path(p, &hover.path))
        });
        if !valid {
            self.hover = None;
            return None;
        }
        let hover = self.hover.as_ref()?;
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
        let state = self.signature_help.as_ref()?;
        let idx = self.active?;
        let open = &self.docs[idx];
        if !open
            .doc
            .path
            .as_deref()
            .is_some_and(|p| Self::same_path(p, &state.path))
        {
            return None;
        }
        let vp_w = self.geom.vp_w;
        let vp_h = self.geom.vp_h;
        let line_idx = state.pos.line.min(open.doc.line_count().saturating_sub(1));
        let line = open.doc.line(line_idx).into_owned();
        let disp = display_col(&line, state.pos.col);
        let x = (self.gutter_w + TEXT_PAD + disp as f32 * self.char_w - open.scroll_x)
            .clamp(4.0, (vp_w - 480.0).max(4.0));
        let sig_idx = state
            .selected_signature
            .min(state.help.signatures.len().saturating_sub(1));
        let sig = &state.help.signatures[sig_idx];
        let param_idx = state.active_parameter;
        let param = sig.parameters.get(param_idx);
        let sig_doc = sig.documentation.as_str();
        let param_doc = param.map(|p| p.documentation.as_str()).unwrap_or("");
        let visible_sigs = state.help.signatures.len().min(4);
        let est_h = visible_sigs as f32 * 20.0
            + (if state.help.signatures.len() > 1 { 16.0 } else { 0.0 })
            + 16.0
            + if !sig_doc.trim().is_empty() { 38.0 } else { 0.0 }
            + if !param_doc.trim().is_empty() { 34.0 } else { 0.0 };
        let mut y = state.pos.line as f32 * LINE_H - open.scroll_y + LINE_H + 2.0;
        if y + est_h > vp_h - 4.0 {
            y = (y - est_h - LINE_H).max(4.0);
        }
        let mut popup = div()
            .id("signature-popup")
            .class("signature-popup")
            .left(px(x))
            .top(px(y))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        for (si, signature) in state.help.signatures.iter().enumerate().take(4) {
            let active = si == sig_idx;
            let class = if active {
                "signature-row active"
            } else {
                "signature-row"
            };
            let mut row = div().id(format!("signature-row-{si}")).class(class);
            let label_chars: Vec<char> = signature.label.chars().collect();
            let highlight = if active {
                param.and_then(|p| {
                    if let Some((start, end)) = p.label_range {
                        if start < end && end <= label_chars.len() {
                            return Some((start, end));
                        }
                    }
                    if p.label.is_empty() {
                        return None;
                    }
                    let needle: Vec<char> = p.label.chars().collect();
                    label_chars
                        .windows(needle.len())
                        .position(|window| window == needle.as_slice())
                        .map(|start| (start, start + needle.len()))
                })
            } else {
                None
            };
            match highlight {
                Some((start, end)) => {
                    let before: String = label_chars[..start].iter().collect();
                    let before_empty = before.is_empty();
                    let mid: String = label_chars[start..end].iter().collect();
                    let after: String = label_chars[end..].iter().collect();
                    if !before_empty {
                        let span_el = if active {
                            span()
                                .id("signature-label")
                                .class("signature-label")
                                .child(before)
                        } else {
                            span().class("signature-label").child(before)
                        };
                        row = row.child(span_el);
                    }
                    row = row.child(
                        span()
                            .id("signature-active-param")
                            .class("signature-active-param")
                            .child(mid),
                    );
                    if !after.is_empty() {
                        let span_el = if active && before_empty {
                            span()
                                .id("signature-label")
                                .class("signature-label")
                                .child(after)
                        } else {
                            span().class("signature-label").child(after)
                        };
                        row = row.child(span_el);
                    }
                }
                None => {
                    let span_el = if active {
                        span()
                            .id("signature-label")
                            .class("signature-label")
                            .child(signature.label.clone())
                    } else {
                        span().class("signature-label").child(signature.label.clone())
                    };
                    row = row.child(span_el);
                }
            }
            popup = popup.child(row);
        }
        if state.help.signatures.len() > 1 {
            popup = popup.child(
                div()
                    .id("signature-count")
                    .class("signature-count")
                    .child(format!(
                        "{} of {}",
                        sig_idx + 1,
                        state.help.signatures.len()
                    )),
            );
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

    /// Borrow the LSP and task diagnostic lists for `path` without cloning.
    /// Render paths use this so a frame never allocates a full copy of the
    /// current document's diagnostics.
    pub(crate) fn diagnostic_slices(&self, path: &Path) -> (&[Diagnostic], &[Diagnostic]) {
        if self.diagnostics.is_empty() && self.task_diagnostics.is_empty() {
            return (&[], &[]);
        }
        if let Some(hit) = self.diagnostics.get(path) {
            let task = if self.task_diagnostics.is_empty() {
                &[][..]
            } else {
                self.task_diagnostics
                    .get(&Self::diag_key(path))
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            };
            return (hit.as_slice(), task);
        }
        let key = Self::diag_key(path);
        let lsp = self
            .diagnostics
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let task = self
            .task_diagnostics
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        (lsp, task)
    }

    pub fn diagnostics_for(&self, path: &Path) -> Vec<Diagnostic> {
        let (lsp, task) = self.diagnostic_slices(path);
        let mut out = Vec::with_capacity(lsp.len() + task.len());
        out.extend_from_slice(lsp);
        out.extend_from_slice(task);
        out
    }

    pub fn workspace_diagnostic_counts(&self) -> (usize, usize) {
        if let Some(cached) = self.diagnostic_counts_cache.get() {
            return cached;
        }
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
        self.diagnostic_counts_cache.set(Some((errors, warnings)));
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

/// Truncate untrusted extension payload text on a UTF-8 boundary.
fn truncate_feature_string(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    const MARKER: &str = "… [truncated]";
    let mut out = String::with_capacity(max_bytes);
    let mut end = max_bytes.saturating_sub(MARKER.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    out.push_str(&text[..end]);
    out.push_str(MARKER);
    out
}

/// Decode normalized code lenses into line/character spans clipped to the
/// document. A lens without a command is kept only when it carries resolve
/// `data`; otherwise it has no target and is ignored.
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
    let mut lenses = Vec::with_capacity(items.len().min(1024));
    for item in items {
        if lenses.len() >= MAX_CODE_LENSES {
            break;
        }
        let Some(lens) = parse_code_lens(item, doc) else {
            continue;
        };
        lenses.push(lens);
    }
    lenses.sort_by_key(|lens| (lens.line, lens.col));
    lenses
}

pub(super) fn parse_code_lens(
    item: &serde_json::Value,
    doc: &TextDocument,
) -> Option<CodeLensSpan> {
    let range = item.get("range")?;
    let start = range.get("start")?;
    let end = range.get("end")?;
    let line = start.get("line").and_then(serde_json::Value::as_u64)? as usize;
    let character = start
        .get("character")
        .and_then(serde_json::Value::as_u64)?;
    let line_count = doc.line_count();
    if line >= line_count {
        return None;
    }
    let command = item.get("command").and_then(serde_json::Value::as_object);
    let command_id = command
        .and_then(|command| command.get("command"))
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty());
    let data = item
        .get("data")
        .filter(|value| !value.is_null())
        .cloned();
    if command_id.is_none() && data.is_none() {
        return None;
    }
    let title = command
        .and_then(|command| command.get("title"))
        .and_then(serde_json::Value::as_str)
        .filter(|title| !title.is_empty())
        .or(command_id)
        .unwrap_or("");
    let title = truncate_feature_string(title, MAX_CODE_LENS_TITLE_BYTES);
    let command_id = match command_id {
        Some(id) => truncate_feature_string(id, MAX_CODE_LENS_COMMAND_BYTES),
        None => String::new(),
    };
    let arguments = command
        .and_then(|command| command.get("arguments"))
        .and_then(serde_json::Value::as_array)
        .map(|args| {
            let mut kept = Vec::new();
            let mut bytes = 0usize;
            for arg in args.iter().take(MAX_CODE_LENS_ARGS) {
                let len = serde_json::to_string(arg)
                    .map(|text| text.len())
                    .unwrap_or(usize::MAX);
                if bytes.saturating_add(len) > MAX_CODE_LENS_ARGS_BYTES {
                    break;
                }
                bytes = bytes.saturating_add(len);
                kept.push(arg.clone());
            }
            kept
        })
        .unwrap_or_default();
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
    Some(CodeLensSpan {
        line,
        col,
        end_line,
        end_col,
        title,
        command: command_id,
        arguments,
        data,
    })
}

fn parse_inlay_command(item: &serde_json::Value) -> Option<(String, Vec<serde_json::Value>)> {
    let command = item.get("command")?;
    let name = match command {
        serde_json::Value::String(name) => name.as_str(),
        serde_json::Value::Object(_) => command.get("command")?.as_str()?,
        _ => return None,
    };
    if name.is_empty() {
        return None;
    }
    let arguments_source = match command {
        serde_json::Value::Object(_) => command.get("arguments"),
        _ => item.get("arguments"),
    };
    let arguments = arguments_source
        .and_then(serde_json::Value::as_array)
        .map(|args| {
            let mut kept = Vec::new();
            let mut bytes = 0usize;
            for arg in args.iter().take(MAX_CODE_LENS_ARGS) {
                let len = serde_json::to_string(arg)
                    .map(|text| text.len())
                    .unwrap_or(usize::MAX);
                if bytes.saturating_add(len) > MAX_CODE_LENS_ARGS_BYTES {
                    break;
                }
                bytes = bytes.saturating_add(len);
                kept.push(arg.clone());
            }
            kept
        })
        .unwrap_or_default();
    Some((
        truncate_feature_string(name, MAX_CODE_LENS_COMMAND_BYTES),
        arguments,
    ))
}

/// Decode one normalized inlay hint (`position` in UTF-16 columns) into a
/// character-column span clipped to the document.
pub(super) fn parse_inlay_hint(
    item: &serde_json::Value,
    doc: &TextDocument,
) -> Option<InlayHintSpan> {
    let position = item.get("position")?;
    let line = position.get("line").and_then(serde_json::Value::as_u64)? as usize;
    let character = position
        .get("character")
        .and_then(serde_json::Value::as_u64)?;
    let label = match item.get("label") {
        Some(serde_json::Value::String(label)) => label.clone(),
        Some(serde_json::Value::Array(parts)) => {
            let mut joined = String::new();
            for part in parts {
                if let Some(value) = part.get("value").and_then(serde_json::Value::as_str) {
                    joined.push_str(value);
                }
            }
            joined
        }
        _ => return None,
    };
    if label.is_empty() || line >= doc.line_count() {
        return None;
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
    let mut text_edits = item
        .get("textEdits")
        .map(parse_text_edits)
        .unwrap_or_default();
    text_edits.truncate(MAX_INLAY_TEXT_EDITS);
    for edit in &mut text_edits {
        if edit.new_text.len() > MAX_INLAY_EDIT_BYTES {
            edit.new_text = truncate_feature_string(&edit.new_text, MAX_INLAY_EDIT_BYTES);
        }
    }
    let command = parse_inlay_command(item);
    let data = item
        .get("data")
        .filter(|value| !value.is_null())
        .cloned();
    Some(InlayHintSpan {
        line,
        col,
        label: truncate_feature_string(&label, MAX_INLAY_LABEL_BYTES),
        kind,
        padding_left,
        padding_right,
        tooltip: truncate_feature_string(&tooltip, MAX_INLAY_TOOLTIP_BYTES),
        text_edits,
        command,
        data,
    })
}

/// Decode normalized inlay hints into character-column spans clipped to the
/// document.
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
    let mut hints = Vec::with_capacity(items.len().min(4096));
    for item in items {
        if hints.len() >= MAX_INLAY_HINTS {
            break;
        }
        let Some(hint) = parse_inlay_hint(item, doc) else {
            continue;
        };
        hints.push(hint);
    }
    hints.sort_by_key(|hint| (hint.line, hint.col));
    hints
}

const MAX_SEMANTIC_TOKEN_DATA: usize = 100_000 * 5;

/// Extract standard LSP semantic token data as a flat u32 array. Malformed
/// trailing entries are ignored instead of failing the whole response.
pub(super) fn lsp_semantic_token_data(result: &serde_json::Value) -> Option<Vec<u32>> {
    let items = result
        .get("data")
        .and_then(serde_json::Value::as_array)
        .or_else(|| result.as_array())?;
    let mut out = Vec::with_capacity(items.len().min(MAX_SEMANTIC_TOKEN_DATA));
    for item in items {
        let Some(value) = item
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
        else {
            break;
        };
        out.push(value);
        if out.len() >= MAX_SEMANTIC_TOKEN_DATA {
            break;
        }
    }
    Some(out)
}

/// Extract a semantic tokens result ID, accepting string and numeric IDs from
/// permissive servers.
pub(super) fn lsp_semantic_result_id(result: &serde_json::Value) -> Option<String> {
    let value = result.get("resultId")?;
    match value {
        serde_json::Value::String(text) if !text.is_empty() => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// Apply a `SemanticTokensDelta` edit list to previously stored encoded data.
/// Returns `None` if any edit is malformed or would exceed the token-data cap.
pub(super) fn apply_lsp_semantic_tokens_delta(
    previous: &[u32],
    result: &serde_json::Value,
) -> Option<Vec<u32>> {
    let edits = result.get("edits")?.as_array()?;
    let mut data = previous.to_vec();
    for edit in edits {
        let start = usize::try_from(edit.get("start")?.as_u64()?).ok()?;
        let delete_count = usize::try_from(edit.get("deleteCount")?.as_u64()?).ok()?;
        if start > data.len() || delete_count > data.len().saturating_sub(start) {
            return None;
        }
        let replacement = match edit.get("data") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(serde_json::Value::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let value = item
                        .as_u64()
                        .and_then(|value| u32::try_from(value).ok())?;
                    out.push(value);
                    if out.len() > MAX_SEMANTIC_TOKEN_DATA {
                        return None;
                    }
                }
                out
            }
            Some(_) => return None,
        };
        let next_len = data
            .len()
            .saturating_sub(delete_count)
            .saturating_add(replacement.len());
        if next_len > MAX_SEMANTIC_TOKEN_DATA {
            return None;
        }
        data.splice(start..start + delete_count, replacement);
    }
    Some(data)
}

fn semantic_modifier_mask(names: &[String], mask: u32) -> u16 {
    let mut bits = 0u16;
    for (index, name) in names.iter().enumerate().take(32) {
        if mask & (1u32 << index) != 0 {
            if let Some(bit) = semantic_modifier_bit(name) {
                bits |= bit;
            }
        }
    }
    bits
}

fn normalized_semantic_modifiers(item: &serde_json::Value) -> u16 {
    let Some(names) = item.get("modifiers").and_then(serde_json::Value::as_array) else {
        return 0;
    };
    let mut bits = 0u16;
    for name in names.iter().filter_map(serde_json::Value::as_str) {
        if let Some(bit) = semantic_modifier_bit(name) {
            bits |= bit;
        }
    }
    bits
}

/// Decode standard LSP `SemanticTokens` delta-encoded data using the server
/// legend into byte-offset spans clipped to the document.
pub(super) fn decode_lsp_semantic_tokens(
    data: &[u32],
    doc: &TextDocument,
    legend: &[String],
    modifier_names: &[String],
) -> Vec<SemanticTokenSpan> {
    let line_count = doc.line_count();
    let mut spans = Vec::with_capacity((data.len() / 5).min(4096));
    let mut line: u64 = 0;
    let mut start: u64 = 0;
    for chunk in data.chunks_exact(5) {
        if spans.len() >= 100_000 {
            break;
        }
        let delta_line = u64::from(chunk[0]);
        let delta_start = u64::from(chunk[1]);
        let length = u64::from(chunk[2]);
        let token_type = u64::from(chunk[3]);
        if delta_line > 0 {
            line = line.saturating_add(delta_line);
            start = delta_start;
        } else {
            start = start.saturating_add(delta_start);
        }
        if length == 0 {
            continue;
        }
        let Some(kind) = usize::try_from(token_type)
            .ok()
            .and_then(|index| legend.get(index))
            .and_then(|name| semantic_token_kind(name))
        else {
            continue;
        };
        let Ok(line_index) = usize::try_from(line) else {
            continue;
        };
        if line_index >= line_count {
            continue;
        }
        let text = doc.line(line_index);
        let start_col = char_col_from_utf16(&text, start.min(u32::MAX as u64) as u32);
        let end16 = start.saturating_add(length).min(u32::MAX as u64) as u32;
        let end_col = char_col_from_utf16(&text, end16);
        if end_col <= start_col {
            continue;
        }
        let start_byte = byte_of_col(&text, start_col);
        let end_byte = byte_of_col(&text, end_col);
        if end_byte > start_byte {
            spans.push(SemanticTokenSpan {
                line: line_index,
                start: start_byte,
                end: end_byte,
                kind,
                modifiers: semantic_modifier_mask(modifier_names, chunk[4]),
            });
        }
    }
    spans.sort_by_key(|span| (span.line, span.start));
    spans
}

#[cfg(test)]
pub(super) fn parse_lsp_semantic_tokens(
    result: &serde_json::Value,
    doc: &TextDocument,
    legend: &[String],
) -> Vec<SemanticTokenSpan> {
    let Some(data) = lsp_semantic_token_data(result) else {
        return Vec::new();
    };
    decode_lsp_semantic_tokens(&data, doc, legend, &[])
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
        let modifiers = normalized_semantic_modifiers(item);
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
                modifiers,
            });
        }
    }
    spans.sort_by_key(|span| (span.line, span.start));
    spans
}

/// Convert LSP TextEdits against the original document and return them sorted
/// bottom-up so applying them in order does not shift later ranges.
fn convert_lsp_workspace_text_edits(
    doc: &TextDocument,
    edits: &[TextEdit],
) -> Vec<(Position, Position, String)> {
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
    converted
}

fn lsp_range_to_doc_range(doc: &TextDocument, range: &LspRange) -> Option<(Position, Position)> {
    let start_line_index = range.start.line as usize;
    let end_line_index = range.end.line as usize;
    if start_line_index >= doc.line_count() || end_line_index >= doc.line_count() {
        return None;
    }
    let start_line = doc.line(start_line_index);
    let end_line = doc.line(end_line_index);
    Some((
        Position::new(
            start_line_index,
            char_col_from_utf16(&start_line, range.start.character),
        ),
        Position::new(
            end_line_index,
            char_col_from_utf16(&end_line, range.end.character),
        ),
    ))
}

/// Apply LSP TextEdits to a document: convert UTF-16 ranges against the
/// original text first, then apply bottom-up so earlier edits do not shift
/// later ranges.
fn apply_edits_to_doc(doc: &mut TextDocument, edits: &[TextEdit]) {
    for (start, end, text) in convert_lsp_workspace_text_edits(doc, edits) {
        doc.apply_edit(start, end, &text);
    }
}

#[derive(Clone, Debug)]
struct OpenWorkspaceDocSnapshot {
    path: PathBuf,
    version: u64,
    text: String,
}

struct PlannedLspOpenEdits {
    path: PathBuf,
    version: u64,
    edits: Vec<(Position, Position, String)>,
}

struct PlannedLspDiskWrite {
    path: PathBuf,
    content: String,
    edits: usize,
}

struct LspWorkspaceEditOutcome {
    effects: Vec<FileOpEffect>,
    open_edits: Vec<PlannedLspOpenEdits>,
    disk_changes: Vec<PathBuf>,
    stats: WorkspaceEditStats,
}

#[derive(Clone, Debug)]
struct WorkspaceEditFollowup {
    command: String,
    arguments: Vec<serde_json::Value>,
}

/// Reject a WorkspaceEdit whose versioned document changes target a document
/// that is not open or has moved on since the server computed the edit.
fn validate_workspace_edit_versions(
    edit: &WorkspaceEdit,
    mut find_version: impl FnMut(&Path) -> Option<u64>,
) -> Result<(), String> {
    for (path, expected) in &edit.versions {
        match find_version(path) {
            Some(actual) if actual == *expected => {}
            Some(actual) => {
                return Err(format!(
                    "stale edit for {}: expected version {expected}, document is at {actual}",
                    path.display()
                ));
            }
            None => {
                return Err(format!(
                    "edit targets a document that is not open: {}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Canonical paths directly targeted by text edits, plus resource-operation
/// subtrees whose open documents may be renamed/replaced before an edit maps
/// onto them. Used to avoid snapshotting unrelated open documents.
fn workspace_edit_open_paths(
    edit: &WorkspaceEdit,
    root_raw: &Path,
) -> (HashSet<PathBuf>, Vec<PathBuf>) {
    let mut exact = HashSet::new();
    let mut subtrees = Vec::new();
    if !edit.files.iter().any(|(_, edits)| !edits.is_empty()) {
        return (exact, subtrees);
    }
    let root_key = canonical_path_key(root_raw);
    let resolve_key = |raw: &Path| -> PathBuf {
        let candidate = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            root_key.join(raw)
        };
        canonical_path_key(&candidate)
    };
    for (path, edits) in &edit.files {
        if !edits.is_empty() {
            exact.insert(resolve_key(path));
        }
    }
    for op in &edit.resource_operations {
        subtrees.push(resolve_key(&op.path));
        if let Some(new_path) = &op.new_path {
            subtrees.push(resolve_key(new_path));
        }
    }
    (exact, subtrees)
}

fn workspace_edit_references_open_path(
    key: &Path,
    exact: &HashSet<PathBuf>,
    subtrees: &[PathBuf],
) -> bool {
    if exact.contains(key) {
        return true;
    }
    subtrees
        .iter()
        .any(|root| key == root || key.starts_with(root))
}

/// Worker-thread half of applying an LSP WorkspaceEdit: validates that every
/// path stays inside the workspace, preflights resource operations and text
/// edits against an in-memory overlay, commits file operations, and writes
/// unopened files. Returns the UI-thread plan for open documents and fs events.
fn run_lsp_workspace_edit_worker(
    edit: WorkspaceEdit,
    root_raw: PathBuf,
    open_docs: Vec<OpenWorkspaceDocSnapshot>,
) -> Result<LspWorkspaceEditOutcome, String> {
    let root = root_raw
        .canonicalize()
        .map_err(|e| format!("cannot resolve workspace root {}: {e}", root_raw.display()))?;

    let mut resolved_ops: Vec<ResolvedFileOp> = Vec::with_capacity(edit.resource_operations.len());
    for op in &edit.resource_operations {
        match op.kind {
            ResourceOperationKind::Create => {
                let path = resolve_workspace_edit_path(&op.path, &root)?;
                resolved_ops.push(ResolvedFileOp::Create {
                    path,
                    overwrite: op.overwrite,
                    ignore_if_exists: op.ignore_if_exists,
                });
            }
            ResourceOperationKind::Delete => {
                let path = resolve_workspace_edit_path(&op.path, &root)?;
                resolved_ops.push(ResolvedFileOp::Delete {
                    path,
                    recursive: op.recursive,
                    ignore_if_not_exists: op.ignore_if_not_exists,
                });
            }
            ResourceOperationKind::Rename => {
                let destination = op
                    .new_path
                    .as_deref()
                    .ok_or_else(|| "rename operation is missing a destination".to_string())?;
                let old_path = resolve_workspace_edit_path(&op.path, &root)?;
                let new_path = resolve_workspace_edit_path(destination, &root)?;
                resolved_ops.push(ResolvedFileOp::Rename {
                    old_path,
                    new_path,
                    overwrite: op.overwrite,
                    ignore_if_exists: op.ignore_if_exists,
                });
            }
        }
    }

    let mut vfs = VirtualFs::new(root.clone());
    let mut effects: Vec<FileOpEffect> = Vec::new();
    for op in &resolved_ops {
        match op {
            ResolvedFileOp::Create {
                path,
                overwrite,
                ignore_if_exists,
            } => {
                let outcome = vfs.create_file(path, *overwrite, *ignore_if_exists)?;
                effects.push(FileOpEffect::Create {
                    path: path.clone(),
                    outcome,
                });
            }
            ResolvedFileOp::Delete {
                path,
                recursive,
                ignore_if_not_exists,
            } => {
                let existed = vfs.delete_path(path, *recursive, *ignore_if_not_exists)?;
                effects.push(FileOpEffect::Delete {
                    path: path.clone(),
                    existed,
                });
            }
            ResolvedFileOp::Rename {
                old_path,
                new_path,
                overwrite,
                ignore_if_exists,
            } => {
                let (renamed, replaced) =
                    vfs.rename_path(old_path, new_path, *overwrite, *ignore_if_exists)?;
                if renamed {
                    effects.push(FileOpEffect::Rename {
                        old_path: old_path.clone(),
                        new_path: new_path.clone(),
                        replaced,
                    });
                }
            }
        }
    }

    // Simulate how open documents' paths change after the file ops.
    let mut open_slots: Vec<Option<(PathBuf, usize)>> = open_docs
        .iter()
        .enumerate()
        .map(|(idx, snapshot)| Some((canonical_path_key(&snapshot.path), idx)))
        .collect();
    for effect in &effects {
        match effect {
            FileOpEffect::Delete {
                path,
                existed: true,
            } => {
                for slot in open_slots.iter_mut() {
                    if slot
                        .as_ref()
                        .is_some_and(|(p, _)| p == path || p.starts_with(path))
                    {
                        *slot = None;
                    }
                }
            }
            FileOpEffect::Rename {
                old_path,
                new_path,
                replaced,
            } => {
                if *replaced {
                    for slot in open_slots.iter_mut() {
                        if let Some((p, _)) = slot.as_mut() {
                            if *p != *old_path && (*p == *new_path || p.starts_with(new_path)) {
                                *slot = None;
                            }
                        }
                    }
                }
                for slot in open_slots.iter_mut() {
                    let Some((p, _)) = slot.as_mut() else {
                        continue;
                    };
                    let mapped = if *p == *old_path {
                        Some(new_path.clone())
                    } else {
                        p.strip_prefix(old_path)
                            .ok()
                            .map(|rel| new_path.join(rel))
                    };
                    if let Some(mapped) = mapped {
                        *p = mapped;
                    }
                }
            }
            _ => {}
        }
    }

    let mut groups: Vec<(PathBuf, Vec<TextEdit>)> = Vec::new();
    for (raw_path, edits) in &edit.files {
        if edits.is_empty() {
            continue;
        }
        let path = resolve_workspace_edit_path(raw_path, &root)?;
        let path = rebase_path_through_effects(&path, &effects).ok_or_else(|| {
            format!(
                "workspace edit targets a path removed by file operations: {}",
                path.display()
            )
        })?;
        if let Some((_, list)) = groups.iter_mut().find(|(existing, _)| existing == &path) {
            list.extend(edits.iter().cloned());
        } else {
            groups.push((path, edits.clone()));
        }
    }

    let mut planned_open: Vec<PlannedLspOpenEdits> = Vec::new();
    let mut planned_disk: Vec<PlannedLspDiskWrite> = Vec::new();
    for (path, list) in groups {
        let open_slot = open_slots
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|(p, _)| p == &path));
        if let Some(open_slot) = open_slot {
            let snapshot_idx = open_slots[open_slot]
                .as_ref()
                .map(|(_, idx)| *idx)
                .expect("matched open slot");
            let snapshot = &open_docs[snapshot_idx];
            let doc = TextDocument::from_text(None, &snapshot.text);
            let converted = convert_lsp_workspace_text_edits(&doc, &list);
            planned_open.push(PlannedLspOpenEdits {
                path,
                version: snapshot.version,
                edits: converted,
            });
            continue;
        }
        let bytes = vfs.read_file(&path)?;
        let text = String::from_utf8(bytes)
            .map_err(|_| format!("file is not valid UTF-8: {}", path.display()))?;
        let mut doc = TextDocument::from_text(None, &text);
        let converted = convert_lsp_workspace_text_edits(&doc, &list);
        for (start, end, replacement) in &converted {
            doc.apply_edit(*start, *end, replacement);
        }
        let content = doc.text();
        vfs.write_file(&path, content.as_bytes().to_vec());
        planned_disk.push(PlannedLspDiskWrite {
            path,
            content,
            edits: list.len(),
        });
    }

    // All validation succeeded: commit filesystem operations with rollback on
    // partial failure.
    let mut committed: Vec<CommittedFileOp> = Vec::new();
    for op in &resolved_ops {
        match commit_file_operation(op) {
            Ok(done) => committed.push(done),
            Err(error) => {
                let mut message = error;
                for previous in committed.iter().rev() {
                    if let Err(rollback_error) = previous.rollback() {
                        message.push_str(&format!(
                            "; workspace edit rollback failure: {rollback_error}"
                        ));
                    }
                }
                return Err(message);
            }
        }
    }

    let mut stats = WorkspaceEditStats::default();
    for done in &committed {
        if let Err(error) = done.finish() {
            stats.errors.push(error);
        }
    }
    let mut disk_changes = Vec::new();
    for write in planned_disk {
        let write_result = (|| -> Result<(), String> {
            if let Some(parent) = write.path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
            }
            std::fs::write(&write.path, write.content.as_bytes())
                .map_err(|e| format!("failed to write {}: {e}", write.path.display()))
        })();
        match write_result {
            Ok(()) => {
                stats.files += 1;
                stats.edits += write.edits;
                disk_changes.push(write.path);
            }
            Err(error) => {
                stats.errors.push(error);
                break;
            }
        }
    }

    Ok(LspWorkspaceEditOutcome {
        effects,
        open_edits: planned_open,
        disk_changes,
        stats,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::lsp::ResourceOperation;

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
                {
                    "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}},
                    "data": {"label": "alpha"}
                },
                {"range": {"start": {"line": 9, "character": 0}, "end": {"line": 9, "character": 1}},
                 "command": {"title": "Out", "command": "lens.out"}}
            ]
        });
        let lenses = parse_code_lenses(&result, &doc);
        assert_eq!(lenses.len(), 3);
        assert_eq!(lenses[0].line, 0);
        assert_eq!(lenses[0].col, 2);
        assert_eq!(lenses[0].end_line, 0);
        assert_eq!(lenses[0].end_col, 3);
        assert_eq!(lenses[0].title, "Run");
        assert_eq!(lenses[0].command, "lens.run");
        assert_eq!(lenses[0].arguments, vec![json!(1), json!("x")]);
        assert_eq!(lenses[1].line, 1);
        assert_eq!(lenses[1].title, "lens.fallback");
        assert!(lenses[1].data.is_none());
        assert_eq!(lenses[2].line, 1);
        assert_eq!(lenses[2].col, 0);
        assert!(lenses[2].command.is_empty());
        assert_eq!(lenses[2].data, Some(json!({"label": "alpha"})));
        assert!(parse_code_lenses(&json!(null), &doc).is_empty());
    }

    #[test]
    fn parses_inlay_hints_with_utf16_positions() {
        let doc = TextDocument::from_text(None, "a😀bc\nsecond\n");
        let result = json!({
            "hints": [
                {
                    "position": {"line": 0, "character": 3},
                    "label": ": i32",
                    "kind": 1,
                    "paddingLeft": true,
                    "tooltip": "Type",
                    "textEdits": [
                        {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "newText": "x"}
                    ],
                    "command": {"title": "Fix", "command": "hint.fix", "arguments": [1, "a"]},
                    "data": {"id": 9}
                },
                {"position": {"line": 1, "character": 2}, "label": [{"value": "name"}, {"value": ": &str"}], "kind": 2, "paddingRight": true},
                {"position": {"line": 9, "character": 0}, "label": ": ignored"},
                {"position": {"line": 0, "character": 0}, "label": ""},
                {"position": {"line": 0, "character": 0}, "label": []}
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
                text_edits: vec![TextEdit {
                    range: LspRange {
                        start: LspPosition { line: 0, character: 0 },
                        end: LspPosition { line: 0, character: 1 },
                    },
                    new_text: "x".into(),
                }],
                command: Some(("hint.fix".into(), vec![json!(1), json!("a")])),
                data: Some(json!({"id": 9})),
            }
        );
        assert_eq!(hints[1].line, 1);
        assert_eq!(hints[1].col, 2);
        assert_eq!(hints[1].label, "name: &str");
        assert_eq!(hints[1].kind, Some(2));
        assert!(hints[1].padding_right);
        assert!(hints[1].text_edits.is_empty());
        assert!(hints[1].command.is_none());
        assert!(hints[1].data.is_none());
        assert!(parse_inlay_hints(&json!(null), &doc).is_empty());
    }

    #[test]
    fn bounds_code_lenses_and_inlay_hints_payloads() {
        let doc = TextDocument::from_text(None, "a😀bc\nsecond\n");
        let huge_title = "t".repeat(MAX_CODE_LENS_TITLE_BYTES * 2);
        let huge_command = "c".repeat(MAX_CODE_LENS_COMMAND_BYTES * 2);
        let huge_arg = "a".repeat(MAX_CODE_LENS_ARGS_BYTES * 2);
        let huge_label = "l".repeat(MAX_INLAY_LABEL_BYTES * 2);
        let huge_tooltip = "q".repeat(MAX_INLAY_TOOLTIP_BYTES * 2);
        let range = json!({
            "start": {"line": 0, "character": 0},
            "end": {"line": 0, "character": 1}
        });
        let many_lenses: Vec<_> = (0..MAX_CODE_LENSES + 8)
            .map(|_| {
                json!({
                    "range": range,
                    "command": {"title": "t", "command": "c"}
                })
            })
            .collect();
        let lenses = parse_code_lenses(&json!({ "lenses": many_lenses }), &doc);
        assert_eq!(lenses.len(), MAX_CODE_LENSES);

        let lens = parse_code_lenses(
            &json!([{
                "range": range,
                "command": {
                    "title": huge_title,
                    "command": huge_command,
                    "arguments": [huge_arg, 1, 2]
                }
            }]),
            &doc,
        );
        assert_eq!(lens.len(), 1);
        assert!(lens[0].title.len() <= MAX_CODE_LENS_TITLE_BYTES);
        assert!(lens[0].command.len() <= MAX_CODE_LENS_COMMAND_BYTES);
        assert!(lens[0].arguments.is_empty());

        let many_hints: Vec<_> = (0..MAX_INLAY_HINTS + 8)
            .map(|_| {
                json!({
                    "position": {"line": 0, "character": 0},
                    "label": "l"
                })
            })
            .collect();
        let hints = parse_inlay_hints(&json!({ "hints": many_hints }), &doc);
        assert_eq!(hints.len(), MAX_INLAY_HINTS);

        let bounded = parse_inlay_hints(
            &json!({
                "hints": [{
                    "position": {"line": 0, "character": 0},
                    "label": huge_label,
                    "tooltip": huge_tooltip
                }]
            }),
            &doc,
        );
        assert_eq!(bounded.len(), 1);
        assert!(bounded[0].label.len() <= MAX_INLAY_LABEL_BYTES);
        assert!(bounded[0].tooltip.len() <= MAX_INLAY_TOOLTIP_BYTES);
    }

    #[test]
    fn completion_filter_uses_precomputed_lowercase_text() {
        let item = |label: &str, filter_text: &str| CompletionItem {
            label: label.to_string(),
            filter_text: filter_text.to_string(),
            insert_text: label.to_string(),
            insert_text_format: 1,
            ..CompletionItem::default()
        };
        let mut state = CompletionState {
            id: 1,
            items: vec![
                item("Alpha", "Älpha"),
                item("Beta", "beta"),
                item("Other", "other"),
            ],
            filter_text_lower: vec!["älpha".into(), "beta".into(), "other".into()],
            filtered: Vec::new(),
            selected: 1,
            query: "ÄL".into(),
            prefix_start: Position::new(0, 0),
            pos: Position::new(0, 2),
            path: PathBuf::from("/tmp/a.rs"),
            auto: false,
            version: 1,
            is_incomplete: false,
        };
        Workbench::refilter_completion(&mut state);
        assert_eq!(state.filtered, vec![0]);
        assert_eq!(state.selected, 0);
        state.query = "ET".into();
        Workbench::refilter_completion(&mut state);
        assert_eq!(state.filtered, vec![1]);
        state.query.clear();
        Workbench::refilter_completion(&mut state);
        assert_eq!(state.filtered, vec![0, 1, 2]);
    }

    #[test]
    fn completion_refilter_preselects_flagged_item() {
        let item = |label: &str, preselected: bool| CompletionItem {
            label: label.to_string(),
            filter_text: label.to_string(),
            insert_text: label.to_string(),
            insert_text_format: 1,
            preselected,
            ..CompletionItem::default()
        };
        let mut state = CompletionState {
            id: 1,
            items: vec![
                item("alpha", false),
                item("beta", true),
                item("gamma", false),
            ],
            filter_text_lower: vec!["alpha".into(), "beta".into(), "gamma".into()],
            filtered: Vec::new(),
            selected: 0,
            query: String::new(),
            prefix_start: Position::new(0, 0),
            pos: Position::new(0, 0),
            path: PathBuf::from("/tmp/a.rs"),
            auto: false,
            version: 1,
            is_incomplete: false,
        };
        Workbench::refilter_completion(&mut state);
        assert_eq!(state.filtered, vec![0, 1, 2]);
        assert_eq!(state.selected, 1);
        state.query = "gamma".into();
        Workbench::refilter_completion(&mut state);
        assert_eq!(state.filtered, vec![2]);
        assert_eq!(state.selected, 0);
    }

    #[test]
    fn parses_lsp_semantic_tokens_deltas_and_legend() {
        let doc = TextDocument::from_text(None, "a😀bc\nsecond\n");
        let legend = vec![
            "keyword".to_string(),
            "variable".to_string(),
            "function".to_string(),
        ];
        let result = json!({
            "resultId": "r1",
            "data": [
                0, 0, 1, 0, 0,
                0, 1, 2, 1, 0,
                1, 0, 6, 0, 0,
                0, 2, 0, 2, 0,
                0, 1, 1, 99, 0
            ]
        });
        let spans = parse_lsp_semantic_tokens(&result, &doc, &legend);
        assert_eq!(spans.len(), 3);
        assert_eq!(
            spans[0],
            SemanticTokenSpan {
                line: 0,
                start: 0,
                end: 1,
                kind: TokenKind::Keyword,
                modifiers: 0,
            }
        );
        assert_eq!(
            spans[1],
            SemanticTokenSpan {
                line: 0,
                start: 1,
                end: 5,
                kind: TokenKind::Variable,
                modifiers: 0,
            }
        );
        assert_eq!(
            spans[2],
            SemanticTokenSpan {
                line: 1,
                start: 0,
                end: 6,
                kind: TokenKind::Keyword,
                modifiers: 0,
            }
        );
        assert!(parse_lsp_semantic_tokens(&json!(null), &doc, &legend).is_empty());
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
                modifiers: 0,
            }
        );
        assert_eq!(
            spans[1],
            SemanticTokenSpan {
                line: 0,
                start: 5,
                end: 6,
                kind: TokenKind::Function,
                modifiers: 0,
            }
        );
        assert_eq!(
            spans[2],
            SemanticTokenSpan {
                line: 1,
                start: 0,
                end: 6,
                kind: TokenKind::Keyword,
                modifiers: 0,
            }
        );
    }

    #[test]
    fn decodes_semantic_modifiers_and_applies_delta_edits() {
        use super::super::{
            SEMANTIC_MODIFIER_ASYNC, SEMANTIC_MODIFIER_DECLARATION,
            SEMANTIC_MODIFIER_DEPRECATED, SEMANTIC_MODIFIER_READONLY,
        };

        let doc = TextDocument::from_text(None, "let alpha = 1\nlet beta = 2\n");
        let types = vec!["keyword".to_string(), "variable".to_string()];
        let modifiers = vec![
            "declaration".to_string(),
            "unknownModifier".to_string(),
            "readonly".to_string(),
            "async".to_string(),
            "deprecated".to_string(),
        ];
        let result = json!({
            "resultId": "r1",
            "data": [0, 0, 3, 0, 0b10101u32, 0, 4, 5, 1, 0b11000u32]
        });
        let raw = lsp_semantic_token_data(&result).unwrap();
        assert_eq!(lsp_semantic_result_id(&result), Some("r1".to_string()));
        let spans = decode_lsp_semantic_tokens(&raw, &doc, &types, &modifiers);
        assert_eq!(spans.len(), 2);
        assert_eq!(
            spans[0].modifiers,
            SEMANTIC_MODIFIER_DECLARATION | SEMANTIC_MODIFIER_READONLY | SEMANTIC_MODIFIER_DEPRECATED
        );
        assert_eq!(
            spans[1].modifiers,
            SEMANTIC_MODIFIER_ASYNC | SEMANTIC_MODIFIER_DEPRECATED
        );

        let delta = json!({
            "resultId": "r2",
            "edits": [
                {
                    "start": 0,
                    "deleteCount": 10,
                    "data": [
                        0, 0, 3, 0, 0,
                        0, 4, 5, 1, 0b00100u32,
                        1, 0, 3, 0, 0
                    ]
                },
                {"start": 15, "deleteCount": 0, "data": [0, 4, 5, 1, 0b00100u32]}
            ]
        });
        let next = apply_lsp_semantic_tokens_delta(&raw, &delta).unwrap();
        assert_eq!(next.len(), 20);
        let spans = decode_lsp_semantic_tokens(&next, &doc, &types, &modifiers);
        assert_eq!(spans.len(), 4);
        assert_eq!(spans[3].line, 1);
        assert_eq!(spans[3].modifiers, SEMANTIC_MODIFIER_READONLY);
        assert!(
            apply_lsp_semantic_tokens_delta(
                &raw,
                &json!({"edits": [{"start": 99, "deleteCount": 0}]})
            )
            .is_none()
        );
        assert!(lsp_semantic_token_data(&json!(null)).is_none());

        let normalized = json!({"tokens": [
            {"line": 0, "start": 4, "length": 5, "type": "variable", "modifiers": ["declaration", "unknown"]}
        ]});
        let spans = parse_semantic_tokens(&normalized, &doc);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].modifiers, SEMANTIC_MODIFIER_DECLARATION);
    }

    #[test]
    fn completion_prefix_helpers_and_trigger_chars() {
        assert_eq!(completion_prefix_start("foo.bar", 0), 0);
        assert_eq!(completion_prefix_start("foo.bar", 3), 0);
        assert_eq!(completion_prefix_start("foo.bar", 4), 4);
        assert_eq!(completion_prefix_start("foo.bar", 7), 4);
        assert_eq!(completion_prefix_start("foo.bar", 99), 7);
        assert_eq!(completion_prefix_start("", 4), 0);

        assert_eq!(
            completion_prefix_query("foo.bar", 4, 7),
            Some("bar".to_string())
        );
        assert_eq!(
            completion_prefix_query("foo.", 4, 4),
            Some(String::new())
        );
        assert_eq!(completion_prefix_query("foo bar", 4, 7), Some("bar".into()));
        assert_eq!(completion_prefix_query("foo. ", 4, 5), None);
        assert_eq!(completion_prefix_query("x = ", 4, 4), None);
        assert_eq!(completion_prefix_query("", 0, 0), None);
        assert_eq!(completion_prefix_query("ab", 0, 5), None);

        assert!(auto_completion_trigger_char('a'));
        assert!(auto_completion_trigger_char('Z'));
        assert!(auto_completion_trigger_char('_'));
        assert!(auto_completion_trigger_char('.'));
        assert!(auto_completion_trigger_char('é'));
        assert!(!auto_completion_trigger_char(' '));
        assert!(!auto_completion_trigger_char('('));
        assert!(!auto_completion_trigger_char('\n'));
    }

    #[test]
    fn completion_response_staleness_checks_path_version_and_position() {
        let pos = Position::new(1, 2);
        assert!(!completion_response_is_stale(true, 3, 3, pos, pos));
        assert!(completion_response_is_stale(false, 3, 3, pos, pos));
        assert!(completion_response_is_stale(true, 2, 3, pos, pos));
        assert!(completion_response_is_stale(
            true,
            3,
            3,
            Position::new(1, 2),
            Position::new(1, 3),
        ));
        assert!(completion_response_is_stale(
            true,
            3,
            3,
            Position::new(0, 2),
            Position::new(1, 2),
        ));
    }

    #[test]
    fn signature_help_response_staleness_checks_path_version_and_position() {
        let pos = Position::new(1, 2);
        assert!(!signature_help_response_is_stale(true, 3, 3, pos, pos));
        assert!(signature_help_response_is_stale(false, 3, 3, pos, pos));
        assert!(signature_help_response_is_stale(true, 2, 3, pos, pos));
        assert!(signature_help_response_is_stale(
            true,
            3,
            3,
            Position::new(1, 2),
            Position::new(1, 3),
        ));
        assert!(signature_help_response_is_stale(
            true,
            3,
            3,
            Position::new(0, 2),
            Position::new(1, 2),
        ));
    }

    #[test]
    fn signature_help_trigger_and_retrigger_matching() {
        let defaults = ProviderCapability::default();
        assert!(signature_help_trigger_matches('(', false, &defaults));
        assert!(signature_help_trigger_matches(',', false, &defaults));
        assert!(!signature_help_trigger_matches('.', false, &defaults));

        let disabled = ProviderCapability {
            enabled: false,
            ..ProviderCapability::default()
        };
        assert!(!signature_help_trigger_matches('(', false, &disabled));
        assert!(!signature_help_trigger_matches('(', true, &disabled));

        let declared = ProviderCapability {
            trigger_characters: vec!["(".into(), "::".into()],
            retrigger_characters: vec![",".into()],
            ..ProviderCapability::default()
        };
        assert!(signature_help_trigger_matches('(', false, &declared));
        assert!(signature_help_trigger_matches(':', false, &declared));
        assert!(!signature_help_trigger_matches(',', false, &declared));
        assert!(signature_help_trigger_matches(',', true, &declared));
        // All trigger characters are also retrigger characters per LSP.
        assert!(signature_help_trigger_matches('(', true, &declared));
        assert!(!signature_help_trigger_matches('.', true, &declared));
    }

    #[test]
    fn signature_help_active_context_is_bounded_lsp_shape() {
        let long_doc = "x".repeat(MAX_SIGNATURE_CONTEXT_TEXT_BYTES + 50);
        let signatures = (0..MAX_SIGNATURE_CONTEXT_SIGNATURES + 3)
            .map(|i| crate::services::lsp::SignatureInformation {
                label: format!("fn_{i}({})", "a".repeat(64)),
                documentation: if i == 0 { long_doc.clone() } else { String::new() },
                parameters: (0..MAX_SIGNATURE_CONTEXT_PARAMETERS + 4)
                    .map(|p| crate::services::lsp::SignatureParameter {
                        label: format!("p{p}"),
                        label_range: None,
                        documentation: if p == 0 { "param doc".into() } else { String::new() },
                    })
                    .collect(),
                active_parameter: Some(1),
            })
            .collect();
        let help = SignatureHelpData {
            signatures,
            active_signature: 0,
            active_parameter: 1,
        };
        let state = signature_help_state(
            help,
            Position::new(2, 3),
            PathBuf::from("/tmp/context.rs"),
        );
        let context = signature_help_active_context(&state);
        assert_eq!(context["activeSignature"], json!(0));
        assert_eq!(context["activeParameter"], json!(1));
        let out_sigs = context["signatures"].as_array().unwrap();
        assert_eq!(out_sigs.len(), MAX_SIGNATURE_CONTEXT_SIGNATURES);
        assert_eq!(
            out_sigs[0]["documentation"].as_str().unwrap().len(),
            MAX_SIGNATURE_CONTEXT_TEXT_BYTES
        );
        let params = out_sigs[0]["parameters"].as_array().unwrap();
        assert_eq!(params.len(), MAX_SIGNATURE_CONTEXT_PARAMETERS);
        assert_eq!(params[0]["label"], json!("p0"));
        assert_eq!(params[0]["documentation"], json!("param doc"));
        assert_eq!(out_sigs[0]["activeParameter"], json!(1));
        assert!(out_sigs[1].get("documentation").is_none());
    }

    #[test]
    fn same_path_compares_equal_paths_without_canonicalization() {
        let a = Path::new("/no/such/bucode-path-a.rs");
        let b = Path::new("/no/such/bucode-path-b.rs");
        assert!(Workbench::same_path(a, a));
        assert!(!Workbench::same_path(a, b));
        // Canonical fallback still equates relative paths with their cwd.
        let cwd = std::env::current_dir().unwrap();
        assert!(Workbench::same_path(Path::new("."), &cwd));
    }

    #[test]
    fn raw_col_in_span_maps_columns_and_tab_halves() {
        assert_eq!(raw_col_in_span("abcdef", 0, 6, 0), Some(0));
        assert_eq!(raw_col_in_span("abcdef", 0, 6, 5), Some(5));
        assert_eq!(raw_col_in_span("abcdef", 0, 6, 6), None);
        assert_eq!(raw_col_in_span("abcdef", 2, 4, 0), Some(2));
        assert_eq!(raw_col_in_span("abcdef", 2, 4, 1), Some(3));
        assert_eq!(raw_col_in_span("abcdef", 2, 4, 2), None);
        assert_eq!(raw_col_in_span("abcdef", 2, 2, 0), None);
        assert_eq!(raw_col_in_span("", 0, 0, 0), None);

        let line = "\tx";
        // The tab spans display columns 0..4 and snaps to the next column
        // when clicked in its right half.
        assert_eq!(raw_col_in_span(line, 0, 2, 0), Some(0));
        assert_eq!(raw_col_in_span(line, 0, 2, 1), Some(0));
        assert_eq!(raw_col_in_span(line, 0, 2, 2), Some(1));
        assert_eq!(raw_col_in_span(line, 0, 2, 3), Some(1));
        assert_eq!(raw_col_in_span(line, 0, 2, 4), Some(1));
        assert_eq!(raw_col_in_span(line, 0, 2, 5), None);
    }

    fn test_hover_box() -> HoverHitbox {
        HoverHitbox {
            vp_x: 0.0,
            vp_y: 0.0,
            vp_w: 400.0,
            vp_h: 200.0,
            gutter_w: 50.0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            char_w: 10.0,
            minimap: false,
        }
    }

    #[test]
    fn hover_hit_test_rejects_gutter_bounds_and_reserved_edges() {
        let doc = TextDocument::from_text(None, "abcdefghijklmnopqrstuvwxyz0123456789\nsecond\n\nxyz");
        let hb = test_hover_box();
        let left = hb.gutter_w + TEXT_PAD;

        // Gutter and text padding are outside the text area.
        assert_eq!(hb.hit_test(&doc, None, left - 0.1, 5.0), None);
        assert_eq!(hb.hit_test(&doc, None, left + 0.1, 5.0), Some(Position::new(0, 0)));
        // Past the last character of the line.
        assert_eq!(hb.hit_test(&doc, None, left + 3.0 * 10.0 + 1.0, 5.0), Some(Position::new(0, 3)));
        assert_eq!(hb.hit_test(&doc, None, left + 36.0 * 10.0 + 1.0, 5.0), None);
        // Empty line has no hover target.
        assert_eq!(hb.hit_test(&doc, None, left + 1.0, 2.0 * LINE_H + 5.0), None);
        // Out-of-document rows and viewport bounds.
        assert_eq!(hb.hit_test(&doc, None, left + 1.0, 4.0 * LINE_H + 5.0), None);
        assert_eq!(hb.hit_test(&doc, None, left + 1.0, 200.0), None);
        assert_eq!(hb.hit_test(&doc, None, left + 1.0, -1.0), None);
        assert_eq!(hb.hit_test(&doc, None, -1.0, 5.0), None);
        assert_eq!(hb.hit_test(&doc, None, 400.0, 5.0), None);

        // Scrollbar strip is excluded even without a minimap.
        let scrollbar_left = 400.0 - SCROLLBAR_W;
        assert_eq!(hb.hit_test(&doc, None, scrollbar_left, 5.0), None);
        assert_eq!(
            hb.hit_test(&doc, None, scrollbar_left - 0.1, 5.0),
            Some(Position::new(0, 32))
        );

        // With a minimap both strips are excluded.
        let mut with_minimap = hb;
        with_minimap.minimap = true;
        let right_edge = 400.0 - SCROLLBAR_W - MINIMAP_W;
        assert_eq!(with_minimap.hit_test(&doc, None, right_edge, 5.0), None);
        assert_eq!(
            with_minimap.hit_test(&doc, None, right_edge - 0.1, 5.0),
            Some(Position::new(0, 25))
        );
    }

    #[test]
    fn hover_hit_test_handles_scroll_tabs_wrap_and_invalid_geometry() {
        let doc = TextDocument::from_text(None, "abcdefghij\n\tx\nabcdefghij");
        let mut hb = test_hover_box();
        let left = hb.gutter_w + TEXT_PAD;

        hb.scroll_x = 20.0;
        assert_eq!(hb.hit_test(&doc, None, left + 0.5, 5.0), Some(Position::new(0, 2)));
        hb.scroll_x = 0.0;
        hb.scroll_y = LINE_H;
        assert_eq!(hb.hit_test(&doc, None, left + 0.5, 5.0), Some(Position::new(1, 0)));
        // Right half of the tab selects the column after it.
        assert_eq!(
            hb.hit_test(&doc, None, left + 2.0 * 10.0 + 0.5, 5.0),
            Some(Position::new(1, 1))
        );
        hb.scroll_y = 0.0;

        // Wrapped layout maps rows to the right span of the logical line.
        let wrap = WrapLayout::build(
            &doc,
            5,
            &[],
            &std::collections::HashSet::new(),
        );
        assert!(!wrap.rows_for_line(0).is_empty());
        assert_eq!(
            hb.hit_test(&doc, Some(&wrap), left + 0.5, 5.0),
            Some(Position::new(0, 0))
        );
        assert_eq!(
            hb.hit_test(&doc, Some(&wrap), left + 4.0 * 10.0 + 0.5, 5.0),
            Some(Position::new(0, 4))
        );
        assert_eq!(
            hb.hit_test(&doc, Some(&wrap), left + 5.0 * 10.0 + 0.5, 5.0),
            None
        );
        assert_eq!(
            hb.hit_test(&doc, Some(&wrap), left + 0.5, LINE_H + 5.0),
            Some(Position::new(0, 5))
        );
        let beyond_wrap = wrap.row_count() as f32 * LINE_H + 5.0;
        assert_eq!(hb.hit_test(&doc, Some(&wrap), left + 0.5, beyond_wrap), None);

        // Invalid geometry never produces a hover position.
        let mut invalid = hb;
        invalid.char_w = 0.0;
        assert_eq!(invalid.hit_test(&doc, None, left, 5.0), None);
        invalid = hb;
        invalid.scroll_x = -1.0;
        assert_eq!(invalid.hit_test(&doc, None, left, 5.0), None);
        assert_eq!(hb.hit_test(&doc, None, f32::NAN, 5.0), None);

        // Viewport offsets are subtracted before hit testing.
        let mut offset = hb;
        offset.vp_x = 10.0;
        offset.vp_y = 5.0;
        assert_eq!(offset.hit_test(&doc, None, 10.0 + left + 0.5, 5.0 + 5.0), Some(Position::new(0, 0)));
        assert_eq!(offset.hit_test(&doc, None, 10.0 + left + 0.5, 4.0), None);
    }

    #[test]
    fn lsp_thread_demand_queue_dedups_and_clears() {
        let key = 1001usize;
        clear_lsp_thread_state(key);
        queue_lsp_demand(key, Language::Plain);
        assert!(take_lsp_demands(key).is_empty());

        queue_lsp_demand(key, Language::Python);
        queue_lsp_demand(key, Language::Python);
        queue_lsp_demand(key, Language::Rust);
        let mut wanted = take_lsp_demands(key);
        wanted.sort_by_key(|lang| lang.name());
        assert_eq!(wanted, vec![Language::Python, Language::Rust]);
        assert!(take_lsp_demands(key).is_empty());

        queue_lsp_demand(key, Language::Python);
        queue_lsp_demand(key, Language::Go);
        clear_lsp_thread_state_for_lang(key, Language::Python);
        assert_eq!(take_lsp_demands(key), vec![Language::Go]);

        queue_lsp_demand(key, Language::Python);
        clear_lsp_thread_state(key);
        assert!(take_lsp_demands(key).is_empty());
    }

    #[test]
    fn lsp_pending_format_queue_dedups_and_scopes_by_language() {
        let key = 1002usize;
        clear_lsp_thread_state(key);
        let a = PathBuf::from("/tmp/a.rs");
        let b = PathBuf::from("/tmp/b.rs");
        let c = PathBuf::from("/tmp/c.py");
        queue_pending_format(key, Language::Rust, a.clone(), true);
        queue_pending_format(key, Language::Rust, b.clone(), false);
        queue_pending_format(key, Language::Python, c.clone(), true);
        queue_pending_format(key, Language::Rust, a.clone(), true);

        let rust = take_pending_formats(key, Language::Rust);
        assert_eq!(rust.len(), 2);
        assert!(rust
            .iter()
            .any(|entry| entry.lang == Language::Rust && entry.path == a && entry.save_after));
        assert!(rust
            .iter()
            .any(|entry| entry.lang == Language::Rust && entry.path == b && !entry.save_after));
        assert!(take_pending_formats(key, Language::Rust).is_empty());

        let python = take_pending_formats(key, Language::Python);
        assert_eq!(python.len(), 1);
        assert_eq!(python[0].path, c);
        assert!(take_pending_formats(key, Language::Python).is_empty());

        queue_pending_format(key, Language::Rust, a.clone(), true);
        queue_pending_format(key, Language::Python, c.clone(), true);
        clear_lsp_thread_state_for_lang(key, Language::Python);
        assert!(take_pending_formats(key, Language::Python).is_empty());
        let remaining = take_pending_formats(key, Language::Rust);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].path, a);

        queue_pending_format(key, Language::Rust, b, false);
        clear_lsp_thread_state(key);
        assert!(take_pending_formats(key, Language::Rust).is_empty());
    }

    #[test]
    fn lsp_spawn_generation_rejects_stale_events_and_clears() {
        let key = 1003usize;
        clear_lsp_thread_state(key);
        let first = next_spawn_generation(key, Language::Rust);
        assert!(spawn_generation_matches(key, Language::Rust, first));
        assert!(!spawn_generation_matches(key, Language::Python, first));

        let second = next_spawn_generation(key, Language::Rust);
        assert_ne!(first, second);
        assert!(!spawn_generation_matches(key, Language::Rust, first));
        assert!(spawn_generation_matches(key, Language::Rust, second));

        clear_lsp_thread_state_for_lang(key, Language::Rust);
        assert!(!spawn_generation_matches(key, Language::Rust, second));

        let third = next_spawn_generation(key, Language::Python);
        assert!(spawn_generation_matches(key, Language::Python, third));
        clear_lsp_thread_state(key);
        assert!(!spawn_generation_matches(key, Language::Python, third));
    }

    fn lsp_test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bucode-lsp-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn workspace_edit_versions_reject_mismatch_and_unopened_documents() {
        let path = PathBuf::from("/ws/a.py");
        let mut edit = WorkspaceEdit::default();
        edit.versions.insert(path.clone(), 4);
        assert!(validate_workspace_edit_versions(&edit, |_| Some(4)).is_ok());

        let err = validate_workspace_edit_versions(&edit, |_| Some(5)).unwrap_err();
        assert!(err.contains("stale edit"), "unexpected error: {err}");
        let err = validate_workspace_edit_versions(&edit, |_| None).unwrap_err();
        assert!(err.contains("not open"), "unexpected error: {err}");
    }

    #[test]
    fn workspace_edit_worker_rejects_paths_outside_workspace() {
        let root = lsp_test_dir("escape-root");
        let outside = lsp_test_dir("escape-outside");
        let canonical_root = root.canonicalize().unwrap();
        let mut edit = WorkspaceEdit::default();
        edit.files.push((
            canonical_root.join("../escape.py"),
            vec![TextEdit {
                range: LspRange {
                    start: LspPosition { line: 0, character: 0 },
                    end: LspPosition { line: 0, character: 0 },
                },
                new_text: "x".into(),
            }],
        ));
        let err = run_lsp_workspace_edit_worker(edit, root.clone(), Vec::new())
            .err()
            .expect("outside path must be rejected");
        assert!(err.contains("escapes workspace"), "unexpected error: {err}");

        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let mut edit = WorkspaceEdit::default();
            edit.resource_operations.push(ResourceOperation {
                kind: ResourceOperationKind::Create,
                path: link.join("created.py"),
                new_path: None,
                overwrite: false,
                ignore_if_exists: false,
                ignore_if_not_exists: false,
                recursive: false,
            });
            let err = run_lsp_workspace_edit_worker(edit, root.clone(), Vec::new())
                .err()
                .expect("symlink escape must be rejected");
            assert!(err.contains("escapes workspace"), "unexpected error: {err}");
            assert!(!outside.join("created.py").exists());
        }

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn workspace_edit_worker_renames_and_rebases_open_and_disk_edits() {
        let root = lsp_test_dir("rename-rebase");
        let old = root.join("old.py");
        let new = root.join("new.py");
        let disk = root.join("disk.py");
        std::fs::write(&old, "value = fmt_me\n").unwrap();
        std::fs::write(&disk, "value = fmt_me\n").unwrap();
        let canonical_old = old.canonicalize().unwrap();
        let canonical_new = root.canonicalize().unwrap().join("new.py");
        let canonical_disk = disk.canonicalize().unwrap();
        let range = LspRange {
            start: LspPosition { line: 0, character: 8 },
            end: LspPosition { line: 0, character: 14 },
        };
        let mut edit = WorkspaceEdit::default();
        edit.resource_operations.push(ResourceOperation {
            kind: ResourceOperationKind::Rename,
            path: canonical_old.clone(),
            new_path: Some(canonical_new.clone()),
            overwrite: true,
            ignore_if_exists: false,
            ignore_if_not_exists: false,
            recursive: false,
        });
        edit.files.push((
            canonical_old.clone(),
            vec![TextEdit {
                range: range.clone(),
                new_text: "other".into(),
            }],
        ));
        edit.files.push((
            canonical_disk.clone(),
            vec![TextEdit {
                range,
                new_text: "other".into(),
            }],
        ));
        let open_docs = vec![OpenWorkspaceDocSnapshot {
            path: old.clone(),
            version: 7,
            text: "value = fmt_me\n".into(),
        }];

        let outcome = run_lsp_workspace_edit_worker(edit, root.clone(), open_docs).unwrap();
        assert_eq!(outcome.stats.files, 1);
        assert_eq!(outcome.stats.edits, 1);
        assert!(outcome.stats.errors.is_empty());
        assert_eq!(outcome.effects.len(), 1);
        assert!(matches!(
            &outcome.effects[0],
            FileOpEffect::Rename { old_path, new_path, replaced: false }
                if old_path == &canonical_old && new_path == &canonical_new
        ));
        assert!(!old.exists());
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "value = fmt_me\n");
        assert_eq!(std::fs::read_to_string(&disk).unwrap(), "value = other\n");
        assert_eq!(outcome.open_edits.len(), 1);
        let plan = &outcome.open_edits[0];
        assert_eq!(plan.path, canonical_new);
        assert_eq!(plan.version, 7);
        assert_eq!(plan.edits.len(), 1);
        assert_eq!(plan.edits[0].0, Position::new(0, 8));
        assert_eq!(plan.edits[0].1, Position::new(0, 14));
        assert_eq!(plan.edits[0].2, "other");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_edit_snapshots_only_referenced_open_paths() {
        let root = lsp_test_dir("snapshot-filter");
        let edited = root.join("edited.py");
        let renamed_dir = root.join("old");
        let renamed_child = renamed_dir.join("child.py");
        let unrelated = root.join("unrelated.py");
        let canonical = |path: &Path| canonical_path_key(path);

        let mut edit = WorkspaceEdit::default();
        edit.files.push((
            canonical(&edited),
            vec![TextEdit {
                range: LspRange {
                    start: LspPosition { line: 0, character: 0 },
                    end: LspPosition { line: 0, character: 1 },
                },
                new_text: "x".into(),
            }],
        ));
        edit.resource_operations.push(ResourceOperation {
            kind: ResourceOperationKind::Rename,
            path: canonical(&renamed_dir),
            new_path: Some(canonical(&root.join("new"))),
            overwrite: false,
            ignore_if_exists: false,
            ignore_if_not_exists: false,
            recursive: true,
        });
        let (exact, subtrees) = workspace_edit_open_paths(&edit, &root);
        assert!(workspace_edit_references_open_path(
            &canonical(&edited),
            &exact,
            &subtrees
        ));
        assert!(workspace_edit_references_open_path(
            &canonical(&renamed_child),
            &exact,
            &subtrees
        ));
        assert!(!workspace_edit_references_open_path(
            &canonical(&unrelated),
            &exact,
            &subtrees
        ));

        // With no text edits, no open snapshots are required for file ops.
        edit.files.clear();
        let (exact, subtrees) = workspace_edit_open_paths(&edit, &root);
        assert!(exact.is_empty());
        assert!(subtrees.is_empty());
        assert!(!workspace_edit_references_open_path(
            &canonical(&edited),
            &exact,
            &subtrees
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_edit_worker_skips_ignored_existing_rename_destination() {
        let root = lsp_test_dir("rename-ignore");
        let old = root.join("old.py");
        let new = root.join("new.py");
        std::fs::write(&old, "old").unwrap();
        std::fs::write(&new, "new").unwrap();
        let mut edit = WorkspaceEdit::default();
        edit.resource_operations.push(ResourceOperation {
            kind: ResourceOperationKind::Rename,
            path: old.canonicalize().unwrap(),
            new_path: Some(root.canonicalize().unwrap().join("new.py")),
            overwrite: false,
            ignore_if_exists: true,
            ignore_if_not_exists: false,
            recursive: false,
        });
        let outcome = run_lsp_workspace_edit_worker(edit, root.clone(), Vec::new()).unwrap();
        assert!(outcome.effects.is_empty());
        assert_eq!(outcome.stats.files, 0);
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "old");
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "new");
        let _ = std::fs::remove_dir_all(&root);
    }
}
