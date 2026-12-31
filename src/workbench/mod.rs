//! The workbench: one view per window that owns every model and draws the
//! VS Code-like shell: title bar, activity bar, side bar, editor area, status
//! bar and the command palette overlay.
//!
//! Views live in submodules as `impl Workbench` blocks. The data models stay
//! UI-free under `crate::model`.

mod chat;
mod cursor_undo;
mod debug;
mod diff;
mod editor;
mod extensions;
mod git;
mod icons;
mod inline_chat;
mod keybindings;
mod lsp;
mod multicursor;
mod navigation;
mod notifications;
mod os_open;
mod output;
mod overlay;
mod panel;
mod problems;
mod settings;
mod sidebar;
mod statusbar;
mod text_input;
mod themes;
mod titlebar;
mod uri;
mod webview;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use blenderui::prelude::*;

pub use diff::{DiffEditorState, MergeEditorState};
pub use keybindings::KeybindingRecording;
pub use notifications::{
    EXTENSION_NOTIFICATION_SOURCE, NotificationCenter, NotificationFilter, NotificationRecord,
    notifications_state_path,
};
pub use output::{
    DEFAULT_OUTPUT_CHANNEL, OutputChannel, OutputEntry, OutputLevelFilter,
    format_output_timestamp,
};

use crate::model::commands::{CommandGroup, canonical_command_id};
use crate::model::document::{
    CaseTransform, DocumentChange, FindMatch, LineCommentMode, Position, Selection, TextDocument,
    display_col, raw_col_for_display,
};
use crate::model::extension_state::ExtensionState;
use crate::model::git::GitStatus;
use crate::model::keymap::{
    Chord, DebugContextState, ExtensionKeybinding, KeyContext, Keymap, parse_sequence,
};
use crate::model::debug::normalize_debug_path;
use crate::model::session::{
    PersistedDataBreakpoint, PersistedExceptionFilter, PersistedFunctionBreakpoint,
    PersistedSourceBreakpoint, SessionFile, SessionState, encode_session, load_session,
    session_path,
};
use crate::model::settings::{
    Settings, Theme, config_dir, parse_jsonc, user_keybindings_path, user_settings_path,
};
use crate::model::syntax::Language;
use crate::model::theme::{ColorTheme, IconTheme};
use crate::model::workspace::{
    SearchHit, Workspace, copy_path_with_overwrite, move_path, parse_relative_entry_path,
};
use crate::services::DebouncedWriter;
use crate::services::lsp::{CompletionItem, Diagnostic, LspClient, SignatureHelpData};
use crate::services::marketplace::MarketplaceExtension;
use crate::services::pty::TerminalSession;
use crate::services::exthost::{
    CommandContribution, ExtQuickPickItem, ExtTreeItem, ExtensionHost, ExtensionInfo,
    ViewContainerContribution, ViewContribution,
};
pub use debug::{
    DapScope, DapStackFrame, DapThread, DapVariable, DataBreakpoint, DebugState, DebugStatus,
    ExceptionFilter, FunctionBreakpoint,
};
pub use chat::{
    ChatContextItem, ChatFollowup, ChatMessage, ChatMode, ChatPart, ChatParticipantEntry,
    ChatRole, ChatSession,
};
pub use inline_chat::InlineChatState;
use crate::services::watcher::{FileWatcher, WatchCallback, WatchEvent};
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use serde_json::Value;
use crate::model::terminal::{TerminalModel, TerminalSearchMatch};

const CSS: &str = include_str!("theme.css");

pub const TITLE_H: f32 = 35.0;
pub const TAB_H: f32 = 35.0;
pub const BREADCRUMB_H: f32 = 22.0;
pub const STATUS_H: f32 = 22.0;
pub const ACTIVITY_W: f32 = 48.0;
pub const SIDEBAR_W: f32 = 300.0;
pub const LINE_H: f32 = 19.0;
pub const FONT_SIZE: f32 = 13.0;
pub const TEXT_PAD: f32 = 12.0;
pub const DEFAULT_CHAR_W: f32 = 7.8;
pub const PANEL_H: f32 = 230.0;
pub const CHAT_SIDEBAR_W: f32 = 380.0;
pub const CHAT_SIDEBAR_MIN_W: f32 = 260.0;
pub const TERM_FONT: f32 = 12.0;
pub const TERM_LINE_H: f32 = 16.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarView {
    Explorer,
    Search,
    SourceControl,
    Run,
    Extensions,
    ExtensionView,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusArea {
    Editor,
    Explorer,
    Search,
    Find,
    Palette,
    Input,
    Title,
    Terminal,
    DebugConsole,
    Chat,
    InlineChat,
    ScmInput,
    Settings,
    Keybindings,
    Diff,
    Merge,
    ExtensionsSearch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchField {
    Query,
    Replace,
    Include,
    Exclude,
}

impl Default for SearchField {
    fn default() -> Self {
        SearchField::Query
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsScope {
    User,
    Workspace,
}

#[derive(Clone, Debug)]
pub struct MinimapBar {
    pub row: usize,
    /// Horizontal offset in minimap pixels from the left edge.
    pub x: f32,
    pub width: f32,
    /// 0 = text, 1 = comment, 2 = keyword, 3 = string/heading,
    /// 4 = number/constant, 5 = type/function/property/tag.
    pub kind: u8,
}

#[derive(Clone, Debug)]
pub struct MinimapCache {
    pub version: u64,
    pub rows: usize,
    pub bars: Rc<Vec<MinimapBar>>,
}

/// Cached `find_all` result for one open document. Find stays open while
/// typing/scrolling, so without this every frame re-scanned the whole file.
#[derive(Clone, Debug)]
pub struct FindCache {
    pub version: u64,
    pub query: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub selection: Option<(Position, Position)>,
    pub matches: Rc<Vec<FindMatch>>,
}

impl OpenDoc {
    fn blank(
        doc: TextDocument,
        scroll_x: f32,
        scroll_y: f32,
        untitled: Option<String>,
        restore_token: Option<u64>,
    ) -> Self {
        let max_line_cols = compute_max_line_cols(&doc);
        let history_version = doc.version;
        Self {
            doc,
            scroll_x,
            scroll_y,
            untitled,
            restore_token,
            pinned: false,
            preview: false,
            backup_version: None,
            max_line_cols,
            minimap: None,
            find_cache: None,
            scope_cache: None,
            bracket_cache: None,
            word_wrap_override: None,
            wrap: None,
            wrap_key: None,
            fold_ranges: Vec::new(),
            fold_ranges_version: None,
            manual_fold_ranges: Vec::new(),
            extension_folds: None,
            ext_folds_requested_version: None,
            semantic_tokens: None,
            semantic_tokens_requested_version: None,
            semantic_tokens_result_id: None,
            semantic_tokens_raw: None,
            semantic_tokens_by_line: HashMap::new(),
            inlay_hints: None,
            inlay_hints_requested_version: None,
            inlay_hints_by_line: HashMap::new(),
            code_lenses: None,
            code_lenses_requested_version: None,
            code_lenses_by_line: HashMap::new(),
            doc_highlights: Vec::new(),
            doc_links: Vec::new(),
            color_infos: Vec::new(),
            provider_fold_ranges: Vec::new(),
            provider_fold_ranges_version: None,
            folds: HashSet::new(),
            extra_cursors: Vec::new(),
            extra_selections: Vec::new(),
            cursor_undo: Vec::new(),
            cursor_redo: Vec::new(),
            cursor_history_version: history_version,
        }
    }

    pub fn fresh(doc: TextDocument, scroll_x: f32, scroll_y: f32, untitled: Option<String>) -> Self {
        Self::blank(doc, scroll_x, scroll_y, untitled, None)
    }

    pub(super) fn set_semantic_tokens(&mut self, version: u64, spans: Vec<SemanticTokenSpan>) {
        let mut by_line: HashMap<usize, Vec<SemanticTokenSpan>> = HashMap::new();
        for span in &spans {
            by_line.entry(span.line).or_default().push(*span);
        }
        self.semantic_tokens = Some((version, spans));
        self.semantic_tokens_by_line = by_line;
    }

    pub(super) fn set_lsp_semantic_tokens(
        &mut self,
        version: u64,
        spans: Vec<SemanticTokenSpan>,
        raw: Vec<u32>,
        result_id: Option<String>,
    ) {
        self.set_semantic_tokens(version, spans);
        self.semantic_tokens_raw = Some(raw);
        self.semantic_tokens_result_id = result_id;
    }

    /// Refresh the cached maximum display width after edits that do not go
    /// through the incremental typing/cursor path (formatting, completion,
    /// extension edits, deletes, workspace edits).
    pub(super) fn refresh_max_line_cols(&mut self) {
        self.max_line_cols = compute_max_line_cols(&self.doc);
    }

    /// Drop every version-keyed or position-dependent cache after the whole
    /// buffer was replaced from disk.
    pub(super) fn reset_caches_after_reload(&mut self) {
        self.refresh_max_line_cols();
        self.minimap = None;
        self.find_cache = None;
        self.scope_cache = None;
        self.bracket_cache = None;
        self.wrap = None;
        self.wrap_key = None;
        self.fold_ranges.clear();
        self.fold_ranges_version = None;
        self.manual_fold_ranges.clear();
        self.extension_folds = None;
        self.ext_folds_requested_version = None;
        self.semantic_tokens = None;
        self.semantic_tokens_requested_version = None;
        self.semantic_tokens_result_id = None;
        self.semantic_tokens_raw = None;
        self.semantic_tokens_by_line.clear();
        self.inlay_hints = None;
        self.inlay_hints_requested_version = None;
        self.inlay_hints_by_line.clear();
        self.code_lenses = None;
        self.code_lenses_requested_version = None;
        self.code_lenses_by_line.clear();
        self.doc_highlights.clear();
        self.doc_links.clear();
        self.doc.clear_linked_editing();
        self.color_infos.clear();
        self.provider_fold_ranges.clear();
        self.provider_fold_ranges_version = None;
        self.folds.clear();
        self.clear_multi_cursors();
        self.clear_cursor_history();
    }

    pub(super) fn set_inlay_hints(&mut self, version: u64, hints: Vec<InlayHintSpan>) {
        let mut by_line: HashMap<usize, Vec<InlayHintSpan>> = HashMap::new();
        for hint in &hints {
            by_line.entry(hint.line).or_default().push(hint.clone());
        }
        self.inlay_hints = Some((version, hints));
        self.inlay_hints_by_line = by_line;
        // Inline hint widths participate in word-wrap boundaries.
        self.wrap_key = None;
    }

    pub(super) fn set_code_lenses(&mut self, version: u64, lenses: Vec<CodeLensSpan>) {
        let mut by_line: HashMap<usize, Vec<CodeLensSpan>> = HashMap::new();
        for lens in &lenses {
            by_line.entry(lens.line).or_default().push(lens.clone());
        }
        self.code_lenses = Some((version, lenses));
        self.code_lenses_by_line = by_line;
    }

    /// Replace one resolved code lens in place, keeping the cached line index
    /// in sync without rebuilding it from every lens on the document.
    pub(super) fn replace_code_lens(
        &mut self,
        version: u64,
        index: usize,
        lens: CodeLensSpan,
    ) -> bool {
        let old_line = {
            let Some((cached_version, lenses)) = self.code_lenses.as_mut() else {
                return false;
            };
            if *cached_version != version || index >= lenses.len() {
                return false;
            }
            let old_line = lenses[index].line;
            lenses[index] = lens.clone();
            old_line
        };
        for line in [old_line, lens.line] {
            let Some((_, lenses)) = self.code_lenses.as_ref() else {
                return false;
            };
            let entries: Vec<CodeLensSpan> = lenses
                .iter()
                .filter(|entry| entry.line == line)
                .cloned()
                .collect();
            if entries.is_empty() {
                self.code_lenses_by_line.remove(&line);
            } else {
                self.code_lenses_by_line.insert(line, entries);
            }
        }
        true
    }

    pub fn restored(
        mut doc: TextDocument,
        anchor: Position,
        cursor: Position,
        scroll_x: f32,
        scroll_y: f32,
        untitled: Option<String>,
    ) -> Self {
        doc.set_selection(anchor, cursor);
        Self::blank(doc, scroll_x, scroll_y, untitled, None)
    }

    /// Tab placeholder shown while the document loads off the UI thread. The
    /// language/path keep tab rendering and session metadata correct; the
    /// text stays empty and the syntax highlighter plain until hydration.
    pub fn placeholder(path: PathBuf, token: u64, scroll_x: f32, scroll_y: f32) -> Self {
        let mut doc = TextDocument::from_text(None, "");
        doc.language = Language::from_path(&path);
        doc.path = Some(path);
        Self::blank(doc, scroll_x, scroll_y, None, Some(token))
    }

    /// Matching bracket pair cached across frames while the document and
    /// cursor are unchanged (scrolling/redraws inside a large brace block).
    pub fn matching_bracket_cached(&mut self) -> Option<(Position, Position)> {
        let version = self.doc.version;
        let cursor = self.doc.cursor();
        if let Some((cached_version, cached_cursor, cached)) = self.bracket_cache {
            if cached_version == version && cached_cursor == cursor {
                return cached;
            }
        }
        let result = self.doc.matching_bracket();
        self.bracket_cache = Some((version, cursor, result));
        result
    }
}

/// Cached breadcrumb symbol lookup for one document. A plain text or symbol-
/// free large file otherwise re-scans every preceding line on each render.
#[derive(Clone, Debug)]
pub struct ScopeSymbolCache {
    pub version: u64,
    pub cursor_line: usize,
    pub header_line: Option<usize>,
    pub name: Option<String>,
}

/// One entry from `keybindings.json`, parsed once at startup/reload and cached
/// so rebuilding the keymap after extension changes avoids re-reading disk.
#[derive(serde::Deserialize)]
struct UserKeybindingRaw {
    key: String,
    command: String,
    #[serde(default)]
    when: Option<String>,
}

/// Restored session metadata for a document whose contents are still loading
/// on the background hydration thread.
#[derive(Clone, Debug)]
struct DeferredDoc {
    path: PathBuf,
    anchor: Position,
    cursor: Position,
    scroll_x: f32,
    scroll_y: f32,
    folds: Vec<usize>,
    /// Hot-exit backup to read instead of the on-disk file, if restored dirty.
    backup_path: Option<PathBuf>,
}

/// Maximum number of recently closed editors available to Reopen Closed Editor.
const MAX_CLOSED_EDITORS: usize = 20;

/// Snapshot of an editor closed by the user so Reopen Closed Editor can bring
/// it back. File buffers reopen from disk; untitled buffers keep their text
/// because it has no other backing store.
#[derive(Clone, Debug)]
struct ClosedEditor {
    path: Option<PathBuf>,
    untitled: Option<String>,
    language: Language,
    anchor: Position,
    cursor: Position,
    scroll_x: f32,
    scroll_y: f32,
    /// Explicitly folded range start lines.
    folds: Vec<usize>,
    /// Untitled buffer text, kept only when there is no file on disk.
    snapshot: Option<String>,
}

enum AutosaveCommand {
    Schedule {
        path: PathBuf,
        version: u64,
        deadline: Instant,
    },
}

/// One lazy scheduler thread per workbench coalesces afterDelay autosave
/// timers for all dirty documents instead of spawning a sleeping thread per
/// edit.
struct SearchJob {
    root: PathBuf,
    files: Arc<Vec<PathBuf>>,
    query: String,
    excludes: Vec<String>,
    options: crate::model::workspace::SearchOptions,
    token: u64,
    generation: u64,
}

struct SearchScheduler {
    tx: Option<Sender<SearchJob>>,
    thread: Option<JoinHandle<()>>,
}

impl SearchScheduler {
    fn new(tx: Sender<SearchJob>, thread: JoinHandle<()>) -> Self {
        Self {
            tx: Some(tx),
            thread: Some(thread),
        }
    }

    fn schedule(&self, job: SearchJob) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.send(job).is_ok())
    }

    fn shutdown(&mut self) {
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for SearchScheduler {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ReplaceJob {
    root: PathBuf,
    files: Arc<Vec<PathBuf>>,
    query: String,
    replacement: String,
    excludes: Vec<String>,
    options: crate::model::workspace::SearchOptions,
    preserve_case: bool,
    token: u64,
    generation: u64,
}

struct ReplaceScheduler {
    tx: Option<Sender<ReplaceJob>>,
    thread: Option<JoinHandle<()>>,
}

impl ReplaceScheduler {
    fn new(tx: Sender<ReplaceJob>, thread: JoinHandle<()>) -> Self {
        Self {
            tx: Some(tx),
            thread: Some(thread),
        }
    }

    fn schedule(&self, job: ReplaceJob) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.send(job).is_ok())
    }

    fn shutdown(&mut self) {
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ReplaceScheduler {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Background worker for Replace All in Files. A newer request cancels the
/// previous one through the shared token and queued stale jobs are skipped
/// before any file is touched.
fn replace_worker(
    rx: mpsc::Receiver<ReplaceJob>,
    ui: UiSender,
    weak: WeakEntity<Workbench>,
    token: Arc<std::sync::atomic::AtomicU64>,
) {
    while let Ok(mut job) = rx.recv() {
        while let Ok(next) = rx.try_recv() {
            job = next;
        }
        let job_token = job.token;
        if token.load(std::sync::atomic::Ordering::SeqCst) != job_token {
            continue;
        }
        let result = {
            let cancelled = || {
                token.load(std::sync::atomic::Ordering::SeqCst) != job_token
            };
            crate::model::workspace::replace_in_files_with_options_cancellable(
                &job.root,
                &job.files,
                &job.query,
                &job.replacement,
                &job.excludes,
                &job.options,
                job.preserve_case,
                &cancelled,
            )
        };
        if token.load(std::sync::atomic::Ordering::SeqCst) != job_token {
            continue;
        }
        let generation = job.generation;
        let _ = ui.send(move |app| {
            weak.update(app, |wb, cx| {
                if generation == wb.search_replace_generation {
                    wb.finish_replace_all(result, cx);
                }
                cx.notify();
            });
        });
    }
}

/// One reusable workspace-search worker. Rapid queries replace the pending
/// job during the debounce window instead of spawning a sleeping thread per
/// keystroke, and a token mismatch cancels an in-flight scan between files.
fn search_worker(
    rx: mpsc::Receiver<SearchJob>,
    ui: UiSender,
    weak: WeakEntity<Workbench>,
    token: Arc<std::sync::atomic::AtomicU64>,
) {
    let mut job = match rx.recv() {
        Ok(job) => job,
        Err(_) => return,
    };
    loop {
        let mut deadline = Instant::now() + Duration::from_millis(80);
        let mut disconnected = false;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            match rx.recv_timeout(remaining) {
                Ok(next) => {
                    job = next;
                    deadline = Instant::now() + Duration::from_millis(80);
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            return;
        }
        let job_token = job.token;
        if token.load(std::sync::atomic::Ordering::SeqCst) != job_token {
            job = match rx.recv() {
                Ok(job) => job,
                Err(_) => return,
            };
            continue;
        }
        let result = {
            let cancelled = || {
                token.load(std::sync::atomic::Ordering::SeqCst) != job_token
            };
            crate::model::workspace::search_text_in_files_with_options_cancellable(
                &job.root,
                &job.files,
                &job.query,
                300,
                &job.excludes,
                &job.options,
                &cancelled,
            )
        };
        if token.load(std::sync::atomic::Ordering::SeqCst) != job_token {
            job = match rx.recv() {
                Ok(job) => job,
                Err(_) => return,
            };
            continue;
        }
        let generation = job.generation;
        let (hits, error) = match result {
            Ok(hits) => (hits, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        let count = hits.len();
        let _ = ui.send(move |app| {
            weak.update(app, |wb, cx| {
                if generation == wb.search_generation {
                    wb.search_results = hits;
                    wb.search_running = false;
                    wb.search_searched = true;
                    wb.search_error = error.clone();
                    wb.status_message = Some(match &error {
                        Some(error) => error.clone(),
                        None => format!(
                            "Search: {count} result{}",
                            if count == 1 { "" } else { "s" }
                        ),
                    });
                }
                cx.notify();
            });
        });
        job = match rx.recv() {
            Ok(job) => job,
            Err(_) => return,
        };
    }
}

struct AutosaveScheduler {
    tx: Option<Sender<AutosaveCommand>>,
    thread: Option<JoinHandle<()>>,
}

impl AutosaveScheduler {
    fn new(tx: Sender<AutosaveCommand>, thread: JoinHandle<()>) -> Self {
        Self {
            tx: Some(tx),
            thread: Some(thread),
        }
    }

    fn schedule(&self, command: AutosaveCommand) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.send(command).is_ok())
    }

    fn shutdown(&mut self) {
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for AutosaveScheduler {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Coalesces dirty-file backup snapshots after a short quiet period so active
/// typing never copies a large buffer on every frame for hot exit.
struct HotExitScheduler {
    tx: Option<Sender<Instant>>,
    thread: Option<JoinHandle<()>>,
}

impl HotExitScheduler {
    fn new(tx: Sender<Instant>, thread: JoinHandle<()>) -> Self {
        Self {
            tx: Some(tx),
            thread: Some(thread),
        }
    }

    fn schedule(&self, deadline: Instant) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| tx.send(deadline).is_ok())
    }

    fn shutdown(&mut self) {
        self.tx.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for HotExitScheduler {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn hot_exit_worker(
    rx: mpsc::Receiver<Instant>,
    ui: UiSender,
    weak: WeakEntity<Workbench>,
) {
    let mut deadline: Option<Instant> = None;
    loop {
        if let Some(due) = deadline {
            let now = Instant::now();
            if due <= now {
                deadline = None;
                let _ = ui.send(move |app| {
                    weak.update(app, |wb, cx| {
                        wb.flush_hot_exit_backups();
                        cx.notify();
                    });
                });
                continue;
            }
            match rx.recv_timeout(due.saturating_duration_since(now)) {
                Ok(next) => deadline = Some(next),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(next) => deadline = Some(next),
                Err(_) => break,
            }
        }
    }
}

fn send_autosave_due(ui: &UiSender, weak: WeakEntity<Workbench>, target: PathBuf, version: u64) {
    let _ = ui.send(move |app| {
        weak.update(app, |wb, cx| {
            if wb.settings.auto_save != "afterDelay" {
                return;
            }
            if wb.autosave_seen.get(&target) != Some(&version) {
                // A newer edit scheduled its own timer.
                return;
            }
            let Some(idx) = wb
                .docs
                .iter()
                .position(|o| o.doc.path.as_ref() == Some(&target))
            else {
                wb.autosave_seen.remove(&target);
                return;
            };
            let (dirty, current) = {
                let open = &wb.docs[idx];
                (open.doc.dirty, open.doc.version)
            };
            if !dirty {
                wb.autosave_seen.remove(&target);
                return;
            }
            if current != version {
                return;
            }
            wb.autosave_seen.remove(&target);
            wb.save_doc_with_reason(idx, true);
            cx.notify();
        });
    });
}

fn autosave_worker(
    rx: mpsc::Receiver<AutosaveCommand>,
    ui: UiSender,
    weak: WeakEntity<Workbench>,
) {
    let mut pending: BTreeMap<PathBuf, (Instant, u64)> = BTreeMap::new();
    loop {
        let next = pending.values().map(|&(deadline, _)| deadline).min();
        if let Some(next) = next {
            let now = Instant::now();
            if next <= now {
                let due: Vec<(PathBuf, u64)> = pending
                    .iter()
                    .filter(|(_, (deadline, _))| *deadline <= now)
                    .map(|(path, &(_, version))| (path.clone(), version))
                    .collect();
                for (path, version) in due {
                    pending.remove(&path);
                    send_autosave_due(&ui, weak, path, version);
                }
                continue;
            }
            match rx.recv_timeout(next.saturating_duration_since(now)) {
                Ok(AutosaveCommand::Schedule {
                    path,
                    version,
                    deadline,
                }) => {
                    pending.insert(path, (deadline, version));
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(AutosaveCommand::Schedule {
                    path,
                    version,
                    deadline,
                }) => {
                    pending.insert(path, (deadline, version));
                }
                Err(_) => break,
            }
        }
    }
}

/// Owned key snapshot for the window title. Compared by borrowing so steady
/// frames never allocate a title string or clone paths/names.
#[derive(Default)]
struct WindowTitleCache {
    title: String,
    webview_id: Option<String>,
    webview_title: String,
    active: Option<usize>,
    doc_path: Option<PathBuf>,
    untitled: Option<String>,
    dirty: bool,
    root_present: bool,
    root_name: String,
}

pub struct OpenDoc {
    pub doc: TextDocument,
    pub scroll_x: f32,
    pub scroll_y: f32,
    /// Display name for buffers that have never been saved.
    pub untitled: Option<String>,
    /// Set while this is a deferred-restore placeholder awaiting its
    /// background load result. Cleared when the real document is installed.
    pub restore_token: Option<u64>,
    /// Pinned tabs are kept permanently and ordered before unpinned tabs.
    pub pinned: bool,
    /// Preview tabs are temporary targets (Explorer single-click, Quick Open)
    /// replaced by the next preview open and promoted on edit or double-click.
    pub preview: bool,
    /// Document version captured in the hot-exit backup file, if one exists.
    pub(super) backup_version: Option<u64>,
    /// Cached maximum display width over the first 5,000 lines; clamp_scroll
    /// uses it so each wheel event does O(1) work instead of rescanning lines.
    pub max_line_cols: usize,
    /// Cached minimap bars keyed by document version and row count.
    pub minimap: Option<MinimapCache>,
    /// Cached find matches keyed by document version, query and case mode.
    pub find_cache: Option<FindCache>,
    /// Cached enclosing-symbol search for breadcrumbs.
    pub scope_cache: Option<ScopeSymbolCache>,
    /// Cached bracket-pair lookup keyed by document version and cursor.
    pub bracket_cache: Option<(u64, Position, Option<(Position, Position)>)>,
    /// Per-model transient word wrap override (`editor.action.toggleWordWrap`).
    /// `None` inherits `editor.wordWrap`; `Some(!setting)` temporarily inverts it.
    pub word_wrap_override: Option<bool>,
    /// Cached word-wrap/fold layout (None when wrapping is off, no folds are
    /// active, or the file is above the wrap line limit).
    pub wrap: Option<crate::model::viewmap::WrapLayout>,
    /// (document version, wrap columns, hash of folded starts)
    wrap_key: Option<(u64, usize, u64)>,
    /// Fold ranges `(start, end)` (inclusive hidden end) detected for this doc.
    pub fold_ranges: Vec<(usize, usize)>,
    fold_ranges_version: Option<u64>,
    /// User-defined folding ranges created from editor selections.
    pub manual_fold_ranges: Vec<(usize, usize)>,
    /// Folding ranges returned by an extension provider for a document version.
    extension_folds: Option<(u64, Vec<(usize, usize)>)>,
    ext_folds_requested_version: Option<u64>,
    /// Semantic token overlays returned by an extension provider, cached by
    /// document version. Offsets are byte offsets within each logical line.
    pub semantic_tokens: Option<(u64, Vec<SemanticTokenSpan>)>,
    semantic_tokens_requested_version: Option<u64>,
    /// Last direct-LSP semantic token result ID and flat encoded data, used
    /// to request and apply `semanticTokens/full/delta` edits.
    pub(super) semantic_tokens_result_id: Option<String>,
    pub(super) semantic_tokens_raw: Option<Vec<u32>>,
    /// Per-line semantic token index built once when a response arrives so
    /// rendering never scans or clones the full span list per frame.
    semantic_tokens_by_line: HashMap<usize, Vec<SemanticTokenSpan>>,
    /// Inline inlay hints returned by an extension provider, cached by
    /// document version. `col` is a character column within the logical line.
    pub inlay_hints: Option<(u64, Vec<InlayHintSpan>)>,
    inlay_hints_requested_version: Option<u64>,
    inlay_hints_by_line: HashMap<usize, Vec<InlayHintSpan>>,
    /// Code lenses returned by an extension provider, cached by document version.
    pub code_lenses: Option<(u64, Vec<CodeLensSpan>)>,
    code_lenses_requested_version: Option<u64>,
    code_lenses_by_line: HashMap<usize, Vec<CodeLensSpan>>,
    /// Provider-computed document highlights for the active cursor position.
    pub doc_highlights: Vec<crate::services::lsp::DocumentHighlight>,
    /// Provider-computed document links (clickable ranges).
    pub doc_links: Vec<crate::services::lsp::DocumentLink>,
    /// Provider-computed color decorators for this document.
    pub color_infos: Vec<crate::services::lsp::ColorInformation>,
    /// Extra provider fold ranges merged with built-in folds.
    pub provider_fold_ranges: Vec<(usize, usize)>,
    pub provider_fold_ranges_version: Option<u64>,
    /// Starts of range-folded logical lines.
    pub folds: HashSet<usize>,
    /// Additional cursor positions for multi-cursor editing (the document's
    /// own cursor/selection is the primary cursor).
    pub extra_cursors: Vec<Position>,
    /// Additional selections for multi-cursor editing (Select Next/All
    /// Occurrences). The document's own selection is the primary selection.
    pub extra_selections: Vec<Selection>,
    /// Bounded Cursor Undo / Cursor Redo stacks for this document.
    cursor_undo: Vec<cursor_undo::CursorStackElement>,
    cursor_redo: Vec<cursor_undo::CursorStackElement>,
    /// Document content version the cursor history belongs to.
    cursor_history_version: u64,
}

impl OpenDoc {
    /// True when there is more than the document's primary selection/cursor.
    pub(super) fn has_multi_cursor(&self) -> bool {
        !self.extra_cursors.is_empty() || !self.extra_selections.is_empty()
    }

    pub(super) fn clear_multi_cursors(&mut self) {
        self.extra_cursors.clear();
        self.extra_selections.clear();
    }
}

/// Load a restored document from its hot-exit backup when present, marking it
/// dirty; otherwise open the clean copy from disk.
fn load_restored_document(path: &Path, backup_path: Option<&Path>) -> std::io::Result<TextDocument> {
    if let Some(backup_path) = backup_path {
        if let Ok(text) = std::fs::read_to_string(backup_path) {
            let mut doc = TextDocument::from_text(Some(path.to_path_buf()), &text);
            doc.dirty = true;
            return Ok(doc);
        }
    }
    TextDocument::open(path)
}

/// Sorted explicit fold starts for deterministic session output.
fn sorted_folds(folds: &HashSet<usize>) -> Vec<usize> {
    let mut out: Vec<usize> = folds.iter().copied().collect();
    out.sort_unstable();
    out
}

/// True when every pending edit is an in-line text change that cannot alter
/// brace/comment/string fold structure (so cached fold ranges stay valid).
fn fold_edit_preserves_ranges(lang: Language, changes: &[DocumentChange]) -> bool {
    if !lang.brace_folds() {
        // Python/YAML indentation folds depend on leading whitespace; other
        // languages have no fold ranges at all.
        return !lang.indent_folds();
    }
    if changes.is_empty() {
        return false;
    }
    changes.iter().all(|change| {
        change.start.line == change.end.line
            && !change.removed.contains('\n')
            && !change.inserted.contains('\n')
            && !has_fold_syntax(&change.removed)
            && !has_fold_syntax(&change.inserted)
    })
}

/// Apply line-count deltas from pending document edits to user-defined fold
/// ranges, then clamp them into the document.
fn shift_manual_folds(
    ranges: &mut Vec<(usize, usize)>,
    changes: &[DocumentChange],
    line_count: usize,
) {
    let newline_count = |text: &str| text.bytes().filter(|&b| b == b'\n').count() as isize;
    for change in changes {
        let delta = newline_count(&change.inserted) - newline_count(&change.removed);
        if delta == 0 {
            continue;
        }
        for (start, end) in ranges.iter_mut() {
            let start_pos = Position::new(*start, 0);
            let change_starts_inside = change.start >= start_pos
                && change.start.line <= *end;
            if change.end <= start_pos {
                // Edit entirely before this range shifts it.
                *start = (*start as isize + delta).max(0) as usize;
                *end = (*end as isize + delta).max(*start as isize) as usize;
            } else if change_starts_inside || change.start < start_pos {
                // Edit touches the range: adjust the end by the line delta.
                *end = (*end as isize + delta).max(*start as isize) as usize;
            }
        }
    }
    ranges.retain_mut(|(start, end)| {
        if *start >= line_count {
            return false;
        }
        *end = (*end).min(line_count.saturating_sub(1));
        *end > *start
    });
}

/// Sort, dedupe and merge fold ranges so each start line maps to the widest
/// hidden end line (binary search by start relies on unique starts).
pub(super) fn merge_fold_ranges(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if end <= start {
            continue;
        }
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

/// One fold range with its 1-based nesting depth and parent index.
#[derive(Clone, Copy, Debug)]
struct FoldRegion {
    start: usize,
    end: usize,
    level: usize,
    parent: Option<usize>,
}

/// Annotate sorted fold ranges with nesting levels and parent indices. Ranges
/// are expected to be nested or disjoint; crossing provider ranges are treated
/// as siblings.
fn fold_regions(ranges: &[(usize, usize)]) -> Vec<FoldRegion> {
    let mut out: Vec<FoldRegion> = Vec::with_capacity(ranges.len());
    let mut stack: Vec<usize> = Vec::new();
    for &(start, end) in ranges {
        if end <= start {
            continue;
        }
        while let Some(&top) = stack.last() {
            if out[top].end >= end {
                break;
            }
            stack.pop();
        }
        let parent = stack.last().copied();
        let index = out.len();
        out.push(FoldRegion {
            start,
            end,
            level: stack.len() + 1,
            parent,
        });
        stack.push(index);
    }
    out
}

/// Line to go to for Go to Parent Fold: from inside a range jump to its start;
/// from a range start jump to the enclosing parent start.
fn parent_fold_line(regions: &[FoldRegion], line: usize) -> Option<usize> {
    let region = innermost_fold_at(regions, line)?;
    if line == region.start {
        region.parent.map(|p| regions[p].start)
    } else {
        Some(region.start)
    }
}

/// Previous fold start at the same nesting level as `line`, matching VS Code's
/// `getPreviousFoldLine` behavior.
fn previous_fold_line(regions: &[FoldRegion], line: usize) -> Option<usize> {
    if let Some(region) = innermost_fold_at(regions, line) {
        if region.start == line {
            let expected_parent = region.parent;
            let parent_start = expected_parent.map(|p| regions[p].start);
            let index = regions.iter().rposition(|r| r.start == region.start)?;
            for r in regions[..index].iter().rev() {
                if parent_start.is_some_and(|min_line| r.start <= min_line) {
                    return None;
                }
                if r.parent == expected_parent {
                    return Some(r.start);
                }
            }
            return None;
        }
    }
    regions.iter().rev().find(|r| r.start < line).map(|r| r.start)
}

/// Next fold start at the same nesting level as `line`, matching VS Code's
/// `getNextFoldLine` behavior.
fn next_fold_line(regions: &[FoldRegion], line: usize) -> Option<usize> {
    if let Some(region) = innermost_fold_at(regions, line) {
        if region.start == line {
            let expected_parent = region.parent;
            let max_line = match expected_parent {
                Some(p) => regions[p].end,
                None => regions.last().map(|r| r.end).unwrap_or(0),
            };
            let index = regions.iter().rposition(|r| r.start == region.start)?;
            for r in regions[index + 1..].iter() {
                if r.start >= max_line {
                    return None;
                }
                if r.parent == expected_parent {
                    return Some(r.start);
                }
            }
            return None;
        }
    }
    regions.iter().find(|r| r.start > line).map(|r| r.start)
}

/// Innermost fold range containing `line` (including its start/end lines).
fn innermost_fold_at(regions: &[FoldRegion], line: usize) -> Option<FoldRegion> {
    regions
        .iter()
        .rev()
        .find(|r| r.start <= line && line <= r.end)
        .copied()
}

fn has_fold_syntax(text: &str) -> bool {
    text.bytes().any(|b| {
        matches!(
            b,
            b'{' | b'}' | b'/' | b'*' | b'\'' | b'"' | b'`' | b'<' | b'\\'
        )
    })
}

/// Longest display width among the first 5,000 lines (used for horizontal
/// scroll clamping without rescanning the document on every scroll event).
pub fn compute_max_line_cols(doc: &TextDocument) -> usize {
    let mut max_disp = 0usize;
    for i in 0..doc.line_count().min(5000) {
        let line = doc.line(i);
        let d = display_col(&line, doc.line_len(i));
        if d > max_disp {
            max_disp = d;
        }
    }
    max_disp
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteMode {
    Command,
    QuickOpen,
    TerminalProfiles,
    TerminalDefaultProfile,
    Branches,
    MergeBranch,
    RebaseBranch,
    Stashes,
    StashDrop,
    ColorTheme,
    IconTheme,
    Symbols,
    References,
    CodeActions,
    CallHierarchy,
    TypeHierarchy,
    DebugConfigs,
    DebugInputPick,
    ReopenWith,
    QuickPick,
}

impl PaletteMode {
    pub(super) fn is_hierarchy(self) -> bool {
        matches!(self, PaletteMode::CallHierarchy | PaletteMode::TypeHierarchy)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HierarchyKind {
    Call,
    Type,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HierarchyDirection {
    Incoming,
    Outgoing,
    Supertypes,
    Subtypes,
}

impl HierarchyDirection {
    pub fn label(self) -> &'static str {
        match self {
            HierarchyDirection::Incoming => "incoming calls",
            HierarchyDirection::Outgoing => "outgoing calls",
            HierarchyDirection::Supertypes => "supertypes",
            HierarchyDirection::Subtypes => "subtypes",
        }
    }

    pub(super) fn palette_mode(self) -> PaletteMode {
        match self {
            HierarchyDirection::Incoming | HierarchyDirection::Outgoing => {
                PaletteMode::CallHierarchy
            }
            HierarchyDirection::Supertypes | HierarchyDirection::Subtypes => {
                PaletteMode::TypeHierarchy
            }
        }
    }
}

impl HierarchyKind {
    pub fn mode(self) -> PaletteMode {
        match self {
            HierarchyKind::Call => PaletteMode::CallHierarchy,
            HierarchyKind::Type => PaletteMode::TypeHierarchy,
        }
    }

    pub fn noun(self) -> &'static str {
        match self {
            HierarchyKind::Call => "call",
            HierarchyKind::Type => "type",
        }
    }
}

#[derive(Clone, Debug)]
pub struct HierarchyTrailEntry {
    pub direction: HierarchyDirection,
    pub lang: Language,
    pub current: crate::services::lsp::HierarchyItem,
    pub relations: Vec<crate::services::lsp::HierarchyRelation>,
}

#[derive(Clone, Debug)]
pub struct HierarchyState {
    pub kind: HierarchyKind,
    pub direction: HierarchyDirection,
    pub lang: Language,
    pub current: crate::services::lsp::HierarchyItem,
    pub relations: Vec<crate::services::lsp::HierarchyRelation>,
    pub trail: Vec<HierarchyTrailEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HierarchyStage {
    Prepare,
    Relations,
}

#[derive(Clone, Debug)]
pub(super) struct HierarchyPending {
    pub kind: HierarchyKind,
    pub direction: HierarchyDirection,
    pub lang: Language,
    pub path: PathBuf,
    pub version: u64,
    pub generation: u64,
    pub stage: HierarchyStage,
}

#[derive(Clone, Debug)]
pub enum PalettePayload {
    Command(&'static str),
    File(PathBuf),
    TerminalProfile(Option<String>),
    TerminalDefaultProfile(Option<String>),
    Branch(String),
    MergeBranch(String),
    RebaseBranch(String),
    StashApply(usize),
    StashDrop(usize),
    Theme(Theme),
    NamedColorTheme(String),
    IconTheme(String),
    ExtensionCommand(String),
    CodeAction(usize),
    DebugConfig(usize),
    DebugInputOption(usize),
    Location {
        path: PathBuf,
        line: usize,
        utf16_col: u32,
    },
    Hierarchy(usize),
    ExtQuickPick(usize),
    ReopenWith {
        path: PathBuf,
        view_type: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeDrag {
    Sidebar,
    ChatSidebar,
    EditorSplit { node_id: usize, boundary: usize },
    Panel,
}

/// Pointer drag in progress on an editor tab. The drag only becomes active
/// after the pointer moves past a small threshold so plain clicks keep
/// behaving as clicks. Drop targets are recomputed from the laid-out tab bars
/// on each move; no allocation or hit-test work happens while idle.
#[derive(Clone, Debug)]
pub struct TabDrag {
    pub group: usize,
    pub doc: usize,
    pub start: (f32, f32),
    pub pointer: (f32, f32),
    pub active: bool,
    pub drop_group: Option<usize>,
    pub drop_index: Option<usize>,
}

const TAB_DRAG_THRESHOLD: f32 = 4.0;
const TAB_DROP_VERTICAL_SLOP: f32 = 24.0;
const EXPLORER_DRAG_THRESHOLD: f32 = 4.0;

/// Pointer drag in progress on an Explorer tree row. Like tab drags the drag
/// only becomes active after a small threshold so plain clicks keep behaving
/// as clicks. Drop targets are folder rows (including the workspace root)
/// captured from the last rendered frame while the drag is in flight.
#[derive(Clone, Debug)]
pub struct ExplorerDrag {
    pub sources: Vec<PathBuf>,
    source_dirs: Vec<bool>,
    pub start: (f32, f32),
    pub pointer: (f32, f32),
    pub active: bool,
    pub copy: bool,
    pub drop_target: Option<PathBuf>,
}

/// Last rendered rectangle of a folder row that can accept an Explorer drop.
#[derive(Clone, Debug)]
pub struct ExplorerRowRect {
    pub path: PathBuf,
    pub rect: TabRect,
}

/// Last rendered rectangle of a tab or tab bar, in window coordinates. Kept
/// only while a tab drag is in flight because `Window::bounds_of` cannot see
/// arbitrary elements while an event listener is running.
#[derive(Clone, Copy, Debug, Default)]
pub struct TabRect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl TabRect {
    fn from_bounds(bounds: Bounds<f32>) -> Self {
        Self {
            x: bounds.origin.x,
            y: bounds.origin.y,
            w: bounds.size.width,
            h: bounds.size.height,
        }
    }

    fn center_x(&self) -> f32 {
        self.x + self.w * 0.5
    }
}

/// One editor group in a split: its open tab indices and active tab.
#[derive(Clone, Debug, Default)]
pub struct EditorGroup {
    pub active: Option<usize>,
    pub tabs: Vec<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitOrientation {
    /// Groups placed side by side (Split Editor Right).
    Horizontal,
    /// Groups stacked top to bottom (Split Editor Down).
    Vertical,
}

/// Nested layout tree for editor groups. Leaves reference indices in
/// [`EditorSplit::groups`]; split nodes store proportional child sizes.
#[derive(Clone, Debug)]
pub enum EditorLayout {
    Leaf(usize),
    Split {
        id: usize,
        orientation: SplitOrientation,
        children: Vec<EditorLayout>,
        weights: Vec<f32>,
    },
}

impl EditorLayout {
    fn split_leaf(
        &mut self,
        target: usize,
        new_group: usize,
        orientation: SplitOrientation,
        new_id: usize,
    ) -> bool {
        match self {
            EditorLayout::Leaf(group) if *group == target => {
                *self = EditorLayout::Split {
                    id: new_id,
                    orientation,
                    children: vec![
                        EditorLayout::Leaf(target),
                        EditorLayout::Leaf(new_group),
                    ],
                    weights: vec![0.5, 0.5],
                };
                true
            }
            EditorLayout::Leaf(_) => false,
            EditorLayout::Split {
                orientation: node_orientation,
                children,
                weights,
                ..
            } => {
                // Splitting along the same axis as this node keeps a flat row/
                // column instead of growing a needlessly deep tree.
                if *node_orientation == orientation {
                    if let Some(pos) = children
                        .iter()
                        .position(|child| matches!(child, EditorLayout::Leaf(g) if *g == target))
                    {
                        let old = weights.get(pos).copied().unwrap_or(1.0);
                        if pos < weights.len() {
                            weights[pos] = old * 0.5;
                            weights.insert(pos + 1, old * 0.5);
                        } else {
                            weights.insert(pos, old);
                        }
                        children.insert(pos + 1, EditorLayout::Leaf(new_group));
                        return true;
                    }
                }
                children
                    .iter_mut()
                    .any(|child| child.split_leaf(target, new_group, orientation, new_id))
            }
        }
    }

    fn remove_leaf(self, target: usize) -> Option<Self> {
        match self {
            EditorLayout::Leaf(group) if group == target => None,
            EditorLayout::Leaf(group) => Some(EditorLayout::Leaf(if group > target {
                group - 1
            } else {
                group
            })),
            EditorLayout::Split {
                id,
                orientation,
                children,
                weights,
            } => {
                let mut next_children = Vec::new();
                let mut next_weights = Vec::new();
                for (index, child) in children.into_iter().enumerate() {
                    let weight = weights
                        .get(index)
                        .copied()
                        .unwrap_or(1.0 / (next_children.len().max(1) as f32));
                    if let Some(updated) = child.remove_leaf(target) {
                        next_children.push(updated);
                        next_weights.push(weight);
                    }
                }
                if next_children.len() == 1 {
                    return next_children.pop();
                }
                if next_children.is_empty() {
                    return None;
                }
                let sum: f32 = next_weights.iter().sum();
                if sum > 0.0 {
                    if (sum - 1.0).abs() > 1e-4 {
                        for weight in &mut next_weights {
                            *weight /= sum;
                        }
                    }
                } else {
                    let equal = 1.0 / next_children.len() as f32;
                    next_weights.fill(equal);
                }
                Some(EditorLayout::Split {
                    id,
                    orientation,
                    children: next_children,
                    weights: next_weights,
                })
            }
        }
    }

    fn orientation_of(&self, node_id: usize) -> Option<SplitOrientation> {
        match self {
            EditorLayout::Leaf(_) => None,
            EditorLayout::Split {
                id,
                orientation,
                children,
                ..
            } => {
                if *id == node_id {
                    Some(*orientation)
                } else {
                    children
                        .iter()
                        .find_map(|child| child.orientation_of(node_id))
                }
            }
        }
    }

    fn adjust(&mut self, node_id: usize, boundary: usize, rel: f32) -> bool {
        match self {
            EditorLayout::Leaf(_) => false,
            EditorLayout::Split {
                id,
                children,
                weights,
                ..
            } => {
                if *id == node_id {
                    if boundary + 1 >= weights.len() {
                        return false;
                    }
                    let before: f32 = weights[..boundary].iter().sum();
                    let pair = weights[boundary] + weights[boundary + 1];
                    let min = if (pair - 1.0).abs() < 0.001 {
                        0.2
                    } else {
                        ((pair * 0.2).max(0.05)).min(pair * 0.5)
                    };
                    let left = (rel - before).clamp(min, (pair - min).max(min));
                    weights[boundary] = left;
                    weights[boundary + 1] = (pair - left).max(0.0);
                    true
                } else {
                    children
                        .iter_mut()
                        .any(|child| child.adjust(node_id, boundary, rel))
                }
            }
        }
    }

    fn equalize(&mut self, node_id: usize, boundary: usize) -> bool {
        match self {
            EditorLayout::Leaf(_) => false,
            EditorLayout::Split {
                id,
                children,
                weights,
                ..
            } => {
                if *id == node_id {
                    if boundary + 1 >= weights.len() {
                        return false;
                    }
                    let half = (weights[boundary] + weights[boundary + 1]) * 0.5;
                    weights[boundary] = half;
                    weights[boundary + 1] = half;
                    true
                } else {
                    children
                        .iter_mut()
                        .any(|child| child.equalize(node_id, boundary))
                }
            }
        }
    }

    fn collect_widths(&self, width: f32, out: &mut [f32]) {
        match self {
            EditorLayout::Leaf(group) => {
                if let Some(slot) = out.get_mut(*group) {
                    *slot = width;
                }
            }
            EditorLayout::Split {
                orientation,
                children,
                weights,
                ..
            } => {
                for (index, child) in children.iter().enumerate() {
                    let weight = weights
                        .get(index)
                        .copied()
                        .unwrap_or(1.0 / children.len().max(1) as f32);
                    let child_width = if *orientation == SplitOrientation::Horizontal {
                        width * weight
                    } else {
                        width
                    };
                    child.collect_widths(child_width, out);
                }
            }
        }
    }

    fn collect_heights(&self, height: f32, out: &mut [f32]) {
        match self {
            EditorLayout::Leaf(group) => {
                if let Some(slot) = out.get_mut(*group) {
                    *slot = height;
                }
            }
            EditorLayout::Split {
                orientation,
                children,
                weights,
                ..
            } => {
                for (index, child) in children.iter().enumerate() {
                    let weight = weights
                        .get(index)
                        .copied()
                        .unwrap_or(1.0 / children.len().max(1) as f32);
                    let child_height = if *orientation == SplitOrientation::Vertical {
                        height * weight
                    } else {
                        height
                    };
                    child.collect_heights(child_height, out);
                }
            }
        }
    }

    /// Whether the target leaf has a horizontal neighbour to its left and/or
    /// a vertical neighbour above it. Used to place group divider borders from
    /// the actual layout tree rather than a group-index heuristic.
    fn group_edges(&self, target: usize) -> (bool, bool) {
        match self {
            EditorLayout::Leaf(group) if *group == target => (false, false),
            EditorLayout::Leaf(_) => (false, false),
            EditorLayout::Split {
                orientation,
                children,
                ..
            } => {
                for (index, child) in children.iter().enumerate() {
                    if !child.contains_group(target) {
                        continue;
                    }
                    let (left, top) = child.group_edges(target);
                    if index == 0 {
                        return (left, top);
                    }
                    return match orientation {
                        SplitOrientation::Horizontal => (true, top),
                        SplitOrientation::Vertical => (left, true),
                    };
                }
                (false, false)
            }
        }
    }

    fn contains_group(&self, target: usize) -> bool {
        match self {
            EditorLayout::Leaf(group) => *group == target,
            EditorLayout::Split { children, .. } => {
                children.iter().any(|child| child.contains_group(target))
            }
        }
    }
}

/// Editor group state. `self.active` always points at the focused group's
/// active document. `groups` holds the tab lists; `layout` is the nested
/// horizontal/vertical split grid. The older `primary_*` / `secondary_*`
/// fields mirror the first two groups for compatibility with existing
/// callers and tests.
#[derive(Clone, Debug)]
pub struct EditorSplit {
    pub primary_active: Option<usize>,
    pub secondary_active: Option<usize>,
    pub primary_tabs: Vec<usize>,
    pub secondary_tabs: Vec<usize>,
    pub active_group: usize,
    pub ratio: f32,
    pub groups: Vec<EditorGroup>,
    /// Effective width fraction for each group (for flat horizontal splits
    /// these match the splitter weights).
    pub ratios: Vec<f32>,
    /// Effective height fraction for each group (for flat vertical splits
    /// these match the splitter weights).
    pub heights: Vec<f32>,
    pub layout: EditorLayout,
    next_layout_id: usize,
}

impl EditorSplit {
    pub fn single(tabs: Vec<usize>, active: Option<usize>) -> Self {
        let mut split = EditorSplit {
            primary_active: active,
            secondary_active: None,
            primary_tabs: tabs.clone(),
            secondary_tabs: Vec::new(),
            active_group: 0,
            ratio: 1.0,
            groups: vec![EditorGroup { active, tabs }],
            ratios: vec![1.0],
            heights: vec![1.0],
            layout: EditorLayout::Leaf(0),
            next_layout_id: 1,
        };
        split.sync_legacy();
        split
    }

    pub fn tabs(&self, group: usize) -> &[usize] {
        self.groups
            .get(group)
            .map(|g| g.tabs.as_slice())
            .unwrap_or(&[])
    }

    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    pub fn active(&self, group: usize) -> Option<usize> {
        self.groups.get(group).and_then(|g| g.active)
    }

    pub fn set_active(&mut self, group: usize, active: Option<usize>) {
        if let Some(g) = self.groups.get_mut(group) {
            g.active = active;
            if let Some(idx) = active {
                if !g.tabs.contains(&idx) {
                    g.tabs.push(idx);
                }
            }
        }
        self.sync_legacy();
    }

    pub fn sync_legacy(&mut self) {
        if self.groups.is_empty() {
            self.primary_active = None;
            self.primary_tabs.clear();
            self.secondary_active = None;
            self.secondary_tabs.clear();
            self.active_group = 0;
            self.ratio = 1.0;
            self.ratios.clear();
            self.heights.clear();
            return;
        }
        if self.active_group >= self.groups.len() {
            self.active_group = self.groups.len() - 1;
        }
        self.primary_active = self.groups[0].active;
        self.primary_tabs = self.groups[0].tabs.clone();
        self.secondary_active = self.groups.get(1).and_then(|g| g.active);
        self.secondary_tabs = self
            .groups
            .get(1)
            .map(|g| g.tabs.clone())
            .unwrap_or_default();
        self.sync_geometry();
    }

    /// Recompute width/height fractions after a splitter drag without cloning
    /// the legacy primary/secondary tab lists on every pointer move.
    fn sync_geometry(&mut self) {
        if self.groups.is_empty() {
            self.ratio = 1.0;
            self.ratios.clear();
            self.heights.clear();
            return;
        }
        let mut ratios = vec![0.0f32; self.groups.len()];
        self.layout.collect_widths(1.0, &mut ratios);
        self.ratios = ratios;
        let mut heights = vec![0.0f32; self.groups.len()];
        self.layout.collect_heights(1.0, &mut heights);
        self.heights = heights;
        self.ratio = self.ratios.first().copied().unwrap_or(1.0);
    }

    /// Insert a new group beside `group` in `orientation`, giving the new
    /// group the active document as its only tab and half of the target's
    /// space along that axis.
    pub fn split_group(
        &mut self,
        group: usize,
        active: Option<usize>,
        orientation: SplitOrientation,
    ) {
        if self.groups.is_empty() {
            *self = Self::single(Vec::new(), active);
            return;
        }
        let group = group.min(self.groups.len() - 1);
        let new_group = self.groups.len();
        let node_id = self.next_layout_id;
        self.next_layout_id += 1;
        self.groups.push(EditorGroup {
            active,
            tabs: active.into_iter().collect(),
        });
        self.layout
            .split_leaf(group, new_group, orientation, node_id);
        self.sync_legacy();
    }

    /// Insert a new group directly to the right of `group`.
    pub fn split_group_after(&mut self, group: usize, active: Option<usize>) {
        self.split_group(group, active, SplitOrientation::Horizontal);
    }

    /// Remove one group and collapse empty split nodes.
    pub fn remove_group_at(&mut self, group: usize) -> Option<EditorGroup> {
        if group >= self.groups.len() {
            return None;
        }
        let removed = self.groups.remove(group);
        let layout = std::mem::replace(&mut self.layout, EditorLayout::Leaf(0));
        self.layout = layout.remove_leaf(group).unwrap_or_else(|| {
            if self.groups.len() <= 1 {
                EditorLayout::Leaf(0)
            } else {
                let id = self.next_layout_id;
                self.next_layout_id += 1;
                let weights = vec![1.0 / self.groups.len() as f32; self.groups.len()];
                EditorLayout::Split {
                    id,
                    orientation: SplitOrientation::Horizontal,
                    children: (0..self.groups.len()).map(EditorLayout::Leaf).collect(),
                    weights,
                }
            }
        });
        if self.active_group == group {
            self.active_group = group.min(self.groups.len().saturating_sub(1));
        } else if self.active_group > group {
            self.active_group -= 1;
        }
        self.sync_legacy();
        Some(removed)
    }
}

#[derive(Clone, Debug)]
pub struct PaletteItem {
    pub label: String,
    pub detail: String,
    pub positions: Vec<usize>,
    pub payload: PalettePayload,
}

#[derive(Debug)]
pub struct PaletteState {
    pub mode: PaletteMode,
    pub query: String,
    pub cursor: usize,
    pub anchor: Option<usize>,
    pub selected: usize,
    pub items: Vec<PaletteItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputPurpose {
    OpenFile,
    OpenFolder,
    SaveAs,
    GoToLine,
    TerminalShell,
    NewBranch,
    InstallVsix,
    RenameSymbol,
    NewFile,
    NewFolder,
    RenameExplorerEntry,
    DuplicateActiveFile,
    RenameActiveFile,
    DebugWatch,
    DebugEditWatch,
    DebugSetVariable,
    DebugLaunchInput,
    DebugFunctionBreakpoint,
    DebugFunctionCondition,
    DebugDataBreakpoint,
    ExtensionInput,
    OutputFilter,
}

/// Pending Explorer file operation associated with an input prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExplorerPrompt {
    NewFile { parent: PathBuf },
    NewFolder { parent: PathBuf },
    Rename { path: PathBuf },
}

/// Explorer copy/cut buffer shared across workspace folders within a window.
#[derive(Clone, Debug, Default)]
pub struct ExplorerClipboard {
    pub paths: Vec<PathBuf>,
    pub cut: bool,
}

/// Outcome of transferring one or more Explorer entries into a target folder,
/// shared by clipboard paste and drag/drop.
#[derive(Debug, Default)]
struct ExplorerTransfer {
    destinations: Vec<PathBuf>,
    moved_sources: Vec<PathBuf>,
    dropped_sources: Vec<PathBuf>,
    error: Option<String>,
}

/// Target metadata for the active-file Duplicate/Rename input prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveFilePrompt {
    pub source: PathBuf,
    pub base: PathBuf,
    pub relative: String,
}

#[derive(Debug)]
pub struct InputState {
    pub title: String,
    pub value: String,
    pub cursor: usize,
    pub anchor: Option<usize>,
    pub placeholder: String,
    pub purpose: InputPurpose,
    pub password: bool,
    pub validation_message: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ExtToastNotification {
    pub id: u64,
    pub request_id: Option<i64>,
    pub level: String,
    pub text: String,
    pub actions: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ExtQuickPickRequest {
    pub request_id: i64,
    pub items: Vec<ExtQuickPickItem>,
    pub title: String,
    pub place_holder: String,
    pub can_pick_many: bool,
}

/// In-flight request to an extension language provider.
#[derive(Clone, Debug)]
pub enum ExtLanguagePending {
    Completion { path: PathBuf, pos: Position, version: u64, auto: bool },
    Hover { path: PathBuf, pos: Position, version: u64 },
    Definition { path: PathBuf, pos: Position, version: u64 },
    References { path: PathBuf, pos: Position, version: u64 },
    DocumentSymbol { path: PathBuf, version: u64 },
    Formatting { path: PathBuf, save_after: bool, version: u64 },
    FormattingRange { path: PathBuf, version: u64 },
    FoldingRanges { path: PathBuf, version: u64 },
    SemanticTokens { path: PathBuf, version: u64 },
    SignatureHelp { path: PathBuf, pos: Position, version: u64 },
    InlayHints { path: PathBuf, version: u64 },
    CodeLenses { path: PathBuf, version: u64 },
}

/// One decoded inline inlay hint.
#[derive(Clone, Debug, PartialEq)]
pub struct InlayHintSpan {
    pub line: usize,
    pub col: usize,
    pub label: String,
    /// 1 = type, 2 = parameter.
    pub kind: Option<u32>,
    pub padding_left: bool,
    pub padding_right: bool,
    pub tooltip: String,
    /// Edits applied when the hint is clicked.
    pub text_edits: Vec<crate::services::lsp::TextEdit>,
    /// Optional command attached to the hint.
    pub command: Option<(String, Vec<serde_json::Value>)>,
    /// Opaque resolve payload for servers supporting inlayHint/resolve.
    pub data: Option<serde_json::Value>,
}

/// One decodable code lens with its command target.
///
/// An unresolved lens returned by a server with `codeLensProvider.resolveProvider`
/// has an empty `command` and carries opaque `data` until `codeLens/resolve`
/// fills in the command.
#[derive(Clone, Debug, PartialEq)]
pub struct CodeLensSpan {
    pub line: usize,
    pub col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub title: String,
    pub command: String,
    pub arguments: Vec<serde_json::Value>,
    pub data: Option<serde_json::Value>,
}

/// Bit flags for standard LSP semantic token modifiers. Unknown modifier names
/// advertised by a server legend are ignored rather than shifting known bits.
pub const SEMANTIC_MODIFIER_DECLARATION: u16 = 1 << 0;
pub const SEMANTIC_MODIFIER_DEFINITION: u16 = 1 << 1;
pub const SEMANTIC_MODIFIER_READONLY: u16 = 1 << 2;
pub const SEMANTIC_MODIFIER_STATIC: u16 = 1 << 3;
pub const SEMANTIC_MODIFIER_DEPRECATED: u16 = 1 << 4;
pub const SEMANTIC_MODIFIER_ABSTRACT: u16 = 1 << 5;
pub const SEMANTIC_MODIFIER_ASYNC: u16 = 1 << 6;
pub const SEMANTIC_MODIFIER_MODIFICATION: u16 = 1 << 7;
pub const SEMANTIC_MODIFIER_DOCUMENTATION: u16 = 1 << 8;
pub const SEMANTIC_MODIFIER_DEFAULT_LIBRARY: u16 = 1 << 9;

pub(crate) const SEMANTIC_MODIFIER_CLASSES: [(u16, &str); 10] = [
    (SEMANTIC_MODIFIER_DECLARATION, "tk-sem-declaration"),
    (SEMANTIC_MODIFIER_DEFINITION, "tk-sem-definition"),
    (SEMANTIC_MODIFIER_READONLY, "tk-sem-readonly"),
    (SEMANTIC_MODIFIER_STATIC, "tk-sem-static"),
    (SEMANTIC_MODIFIER_DEPRECATED, "tk-sem-deprecated"),
    (SEMANTIC_MODIFIER_ABSTRACT, "tk-sem-abstract"),
    (SEMANTIC_MODIFIER_ASYNC, "tk-sem-async"),
    (SEMANTIC_MODIFIER_MODIFICATION, "tk-sem-modification"),
    (SEMANTIC_MODIFIER_DOCUMENTATION, "tk-sem-documentation"),
    (SEMANTIC_MODIFIER_DEFAULT_LIBRARY, "tk-sem-defaultLibrary"),
];

pub(crate) fn semantic_modifier_bit(name: &str) -> Option<u16> {
    Some(match name {
        "declaration" => SEMANTIC_MODIFIER_DECLARATION,
        "definition" => SEMANTIC_MODIFIER_DEFINITION,
        "readonly" => SEMANTIC_MODIFIER_READONLY,
        "static" => SEMANTIC_MODIFIER_STATIC,
        "deprecated" => SEMANTIC_MODIFIER_DEPRECATED,
        "abstract" => SEMANTIC_MODIFIER_ABSTRACT,
        "async" => SEMANTIC_MODIFIER_ASYNC,
        "modification" => SEMANTIC_MODIFIER_MODIFICATION,
        "documentation" => SEMANTIC_MODIFIER_DOCUMENTATION,
        "defaultLibrary" => SEMANTIC_MODIFIER_DEFAULT_LIBRARY,
        _ => return None,
    })
}

/// One decoded semantic token applied over syntax highlighting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemanticTokenSpan {
    pub line: usize,
    pub start: usize,
    pub end: usize,
    pub kind: crate::model::syntax::TokenKind,
    pub modifiers: u16,
}

#[derive(Clone, Debug)]
pub enum ConfirmAction {
    CloseTab(usize, usize),
    CloseAll,
    /// Close the opened folder after resolving dirty buffers.
    CloseFolder,
    /// Close a batch of documents, either everywhere (`group == None`) or
    /// only tabs in one editor group (`group == Some(group)`).
    CloseEditors { docs: Vec<usize>, group: Option<usize> },
    DiscardFile { rel_path: std::path::PathBuf, untracked: bool },
    DeletePath { path: PathBuf, is_dir: bool },
    /// Delete a multi-selected batch of Explorer entries after confirmation.
    DeletePaths { paths: Vec<PathBuf> },
    RevertFile(usize),
    DuplicateActiveFile { source: PathBuf, destination: PathBuf },
}

#[derive(Debug)]
pub struct ConfirmState {
    pub message: String,
    pub action: ConfirmAction,
}

#[derive(Clone, Debug)]
pub struct ExtPickState {
    pub request_id: i64,
    /// `quickPick` or `message` (notification with action items).
    pub kind: String,
    pub title: String,
    pub placeholder: String,
    pub query: String,
    pub cursor: usize,
    pub anchor: Option<usize>,
    pub items: Vec<crate::services::exthost::ExtUiItem>,
    /// Indices into `items` matching `query`.
    pub filtered: Vec<usize>,
    /// Selected row within `filtered`.
    pub selected: usize,
    pub can_pick_many: bool,
    pub checked: Vec<bool>,
}

#[derive(Clone, Debug)]
pub struct ExtNotification {
    pub request_id: i64,
    /// `info`, `warning`, or `error`.
    pub level: String,
    pub message: String,
    pub detail: String,
    pub items: Vec<crate::services::exthost::ExtUiItem>,
}

#[derive(Clone, Debug)]
pub struct ExtInputState {
    pub request_id: i64,
    /// `inputBox`, `openDialog`, or `saveDialog`.
    pub kind: String,
    pub title: String,
    pub message: String,
    pub prompt: String,
    pub placeholder: String,
    pub value: String,
    pub cursor: usize,
    pub anchor: Option<usize>,
    pub password: bool,
    pub validation_message: Option<String>,
    pub can_select_many: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ExtProgressState {
    pub title: String,
    pub message: String,
    pub value: Option<f64>,
    pub cancellable: bool,
    /// `window`, `notification`, or `scm`.
    pub location: String,
}

#[derive(Debug)]
pub enum Overlay {
    None,
    Palette(PaletteState),
    Input(InputState),
    Confirm(ConfirmState),
    ExtPick(ExtPickState),
    ExtInput(ExtInputState),
}

/// Clipboard operations requested by the extension host. They are queued on
/// the UI thread and completed in `render` where a `Window` is available.
#[derive(Debug)]
pub(super) enum ExtClipboardOp {
    Read(i64),
    Write(i64, String),
}

#[derive(Clone, Debug)]
pub enum ContextMenuTarget {
    Editor,
    EditorTab { group: usize, doc: usize },
    WebviewTab { panel_id: String },
    Explorer { path: PathBuf, is_dir: bool },
    ExtTreeItem {
        view_id: String,
        handle: String,
        context_value: Option<String>,
        resource_uri: Option<String>,
    },
    /// Contributed menu opened from an arbitrary workbench surface.
    ExtMenu {
        location: String,
        ctx: KeyContext,
        args: Vec<Value>,
    },
}

#[derive(Clone, Debug)]
pub struct ContextMenuState {
    pub x: f32,
    pub y: f32,
    pub target: ContextMenuTarget,
    pub submenus: Vec<String>,
}

/// Open overflow menu for a contributed view's `view/title` actions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExtViewMenuState {
    pub view_id: String,
    pub x: f32,
    pub y: f32,
    pub root_submenu: Option<String>,
    pub submenus: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelTab {
    Problems,
    Output,
    DebugConsole,
    Terminal,
    Chat,
    Extension,
}

impl PanelTab {
    pub fn name(self) -> &'static str {
        match self {
            PanelTab::Problems => "Problems",
            PanelTab::Output => "Output",
            PanelTab::DebugConsole => "Debug Console",
            PanelTab::Terminal => "Terminal",
            PanelTab::Chat => "Chat",
            PanelTab::Extension => "Extension",
        }
    }

    pub fn from_name(name: &str) -> PanelTab {
        match name {
            "Problems" => PanelTab::Problems,
            "Debug Console" => PanelTab::DebugConsole,
            "Terminal" => PanelTab::Terminal,
            "Chat" => PanelTab::Chat,
            "Extension" => PanelTab::Extension,
            _ => PanelTab::Output,
        }
    }
}

pub struct TerminalView {
    pub model: TerminalModel,
    pub session: Option<TerminalSession>,
    /// When set, this view is backed by an extension pseudoterminal
    /// (`window.createTerminal({ pty })`) rather than a local PTY process.
    pub ext_pty_id: Option<i64>,
    pub rows: usize,
    pub cols: usize,
    pub generation: u64,
    pub exited: Option<i32>,
    pub scroll_back: usize,
    /// Mouse selection in absolute scrollback+screen coordinates: (row, col).
    pub selection_anchor: Option<(usize, usize)>,
    pub selection_head: Option<(usize, usize)>,
    pub selecting: bool,
    /// Right-click context menu position relative to the terminal element.
    pub menu_pos: Option<(f32, f32)>,
}

/// A concurrent extension terminal beyond the primary visible terminal.
pub struct ExtTerminal {
    pub id: String,
    pub name: String,
    pub view: TerminalView,
}

/// A concurrent task terminal beyond the primary visible terminal.
pub struct TaskTerminal {
    pub execution_id: String,
    pub label: String,
    pub is_background: bool,
    pub is_custom: bool,
    pub closed: bool,
    pub problem_matcher: Option<crate::model::task::TaskProblemMatcherSet>,
    pub view: TerminalView,
}

#[derive(Clone, Debug)]
pub struct CompletionState {
    /// Monotonic popup generation used to discard stale resolve responses.
    pub id: u64,
    pub items: Vec<CompletionItem>,
    /// Lowercased `filter_text` for each item, computed once when the list is
    /// built/merged so per-keystroke filtering does not allocate.
    pub filter_text_lower: Vec<String>,
    /// Indices into `items` that match `query`, in server order.
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub query: String,
    /// Start of the identifier being completed (replaced on accept).
    pub prefix_start: Position,
    pub pos: Position,
    pub path: PathBuf,
    /// True when the popup was opened automatically while typing. Auto
    /// popups let the editor apply printable characters/backspace normally and
    /// update the query from the document; explicit popups filter in place.
    pub auto: bool,
    /// Document version at request/update time; used to discard stale lists.
    pub version: u64,
    /// Server reported `isIncomplete`; typing should re-request the list.
    pub is_incomplete: bool,
}

#[derive(Clone, Debug)]
pub struct InlineCompletionCommand {
    pub command: String,
    pub title: String,
    pub arguments: Vec<Value>,
}

#[derive(Clone, Debug)]
pub struct InlineCompletionItemState {
    pub insert_text: String,
    pub filter_text: Option<String>,
    /// Replacement range (0-based document positions) when supplied by the
    /// provider; `None` inserts at the cursor.
    pub range: Option<(Position, Position)>,
    pub snippet: bool,
    pub command: Option<InlineCompletionCommand>,
}

#[derive(Clone, Debug)]
pub struct InlineCompletionState {
    pub items: Vec<InlineCompletionItemState>,
    pub selected: usize,
    pub pos: Position,
    pub path: PathBuf,
    pub version: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct InlineActivitySnapshot {
    pub active: Option<usize>,
    pub editor_focus: bool,
    pub path: Option<PathBuf>,
    pub version: Option<u64>,
    pub cursor: Option<Position>,
    pub selection: Option<(Position, Position)>,
}

#[derive(Clone, Debug, Default)]
pub struct ExtStatusItem {
    pub text: String,
    pub tooltip: Option<String>,
    pub command: Option<String>,
    pub visible: bool,
    /// VS Code `StatusBarAlignment`: `1` = left, `2` = right. Any other
    /// value (including the default `0`) falls back to left.
    pub alignment: i32,
    /// VS Code priority: higher values are placed further left within the
    /// item's alignment group.
    pub priority: i32,
    /// Optional foreground color (`ThemeColor` id or safe hex color).
    pub color: Option<String>,
    /// Optional background color (`ThemeColor` id or safe hex color).
    pub background_color: Option<String>,
    /// Accessible name (`StatusBarItem.name`).
    pub name: String,
    /// Language status severity: 0 information, 1 warning, 2 error.
    pub severity: i32,
    /// Language status busy indicator.
    pub busy: bool,
}

#[derive(Clone, Debug)]
pub struct ExtTreeItemNode {
    pub handle: String,
    /// Stable expansion key (`TreeItem.id` when provided, otherwise label).
    pub key: String,
    pub label: String,
    pub description: Option<String>,
    pub tooltip: Option<String>,
    pub icon: Option<String>,
    /// Whether `icon` resolved to an existing filesystem path when the item
    /// was received from the extension host. Cached so rendering never stats
    /// the filesystem per frame.
    pub icon_path_ok: bool,
    /// 0 none, 1 collapsed, 2 expanded.
    pub collapsible_state: u8,
    pub command: Option<(String, Vec<Value>)>,
    pub context_value: Option<String>,
    pub resource_uri: Option<String>,
}

impl ExtTreeItemNode {
    fn from_contribution(item: ExtTreeItem) -> Self {
        let key = item
            .id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| item.label.clone());
        let command = item
            .command
            .map(|cmd| (cmd.command, cmd.arguments));
        let icon_path_ok = item.icon.as_deref().is_some_and(|icon| {
            let trimmed = icon.trim();
            !trimmed.is_empty()
                && !icons::is_named_icon(trimmed)
                && std::path::Path::new(trimmed).is_file()
        });
        Self {
            handle: item.handle,
            key,
            label: item.label,
            description: item.description,
            tooltip: item.tooltip,
            icon: item.icon,
            icon_path_ok,
            collapsible_state: item.collapsible_state,
            command,
            context_value: item.context_value,
            resource_uri: item.resource_uri,
        }
    }

    pub fn is_collapsible(&self) -> bool {
        self.collapsible_state > 0
    }
}

#[derive(Clone, Debug, Default)]
pub struct ExtTreeViewState {
    pub view_id: String,
    pub roots: Vec<ExtTreeItemNode>,
    /// Children keyed by parent expansion key.
    pub children: BTreeMap<String, Vec<ExtTreeItemNode>>,
    pub expanded: HashSet<String>,
    /// Parent keys whose children are currently requested.
    pub pending: HashSet<String>,
    pub requested: bool,
    pub error: Option<String>,
    handle_keys: HashMap<String, String>,
}

impl ExtTreeViewState {
    pub fn children_of(&self, key: &str) -> Option<&Vec<ExtTreeItemNode>> {
        self.children.get(key)
    }
}

#[derive(Clone, Debug, Default)]
pub struct ExtWebviewPanel {
    pub id: String,
    pub view_type: String,
    pub title: String,
    pub html: String,
    pub received_messages: Vec<Value>,
    pub sent_messages: Vec<Value>,
    /// Backing file for custom editors opened through `CustomEditorProvider`.
    pub resource_path: Option<PathBuf>,
}

/// State for a contributed `type: "webview"` sidebar view.
#[derive(Clone, Debug, Default)]
pub struct ExtWebviewViewState {
    pub view_id: String,
    pub html: String,
    pub received_messages: Vec<Value>,
    pub sent_messages: Vec<Value>,
    pub requested: bool,
}

#[derive(Clone, Debug)]
pub struct HoverState {
    pub text: String,
    pub pos: Position,
    pub path: PathBuf,
    pub version: u64,
}

#[derive(Clone, Debug)]
pub struct SignatureHelpState {
    pub data: SignatureHelpData,
    pub help: SignatureHelpData,
    pub pos: Position,
    pub path: PathBuf,
    pub selected_signature: usize,
    pub active_parameter: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionDirection {
    Expand,
    Shrink,
}

#[derive(Clone, Debug)]
pub struct SelectionPendingState {
    pub path_key: PathBuf,
    pub version: u64,
    pub pos: crate::services::lsp::LspPosition,
    pub direction: SelectionDirection,
    pub base: (Position, Position),
    pub cursor: Position,
}

#[derive(Clone, Debug)]
pub struct SelectionChainState {
    pub path_key: PathBuf,
    pub version: u64,
    pub chain: Vec<crate::services::lsp::LspRange>,
    pub index: usize,
    pub cursor: Position,
}

#[derive(Debug, Default)]
pub struct FindState {
    pub open: bool,
    pub query: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub index: usize,
    pub replace_open: bool,
    pub replace: String,
    pub focus_replace: bool,
    /// Restrict matching to the captured editor selection.
    pub in_selection: bool,
    /// Editor range captured when Find in Selection was enabled.
    pub selection_range: Option<(Position, Position)>,
    /// Project the match's casing onto replacement text.
    pub preserve_case: bool,
}

/// VS Code-style terminal find widget state. Matches are cached against the
/// terminal model's content revision so output bursts do not rescan the grid
/// unless the find widget is open and the visible buffer actually changed.
#[derive(Debug, Default)]
pub struct TerminalSearchState {
    pub open: bool,
    pub query: String,
    pub case_sensitive: bool,
    pub index: usize,
    pub matches: Vec<TerminalSearchMatch>,
    cache: Option<TerminalSearchCache>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TerminalSearchCache {
    generation: u64,
    revision: u64,
    query: String,
    case_sensitive: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Geom {
    pub vp_x: f32,
    pub vp_y: f32,
    pub vp_w: f32,
    pub vp_h: f32,
    pub win_w: f32,
    pub win_h: f32,
}

impl Default for Geom {
    fn default() -> Self {
        Geom {
            vp_x: ACTIVITY_W + SIDEBAR_W,
            vp_y: TITLE_H + TAB_H + BREADCRUMB_H,
            vp_w: 800.0,
            vp_h: 500.0,
            win_w: 1280.0,
            win_h: 800.0,
        }
    }
}

pub struct Workbench {
    pub workspace: Workspace,
    pub docs: Vec<OpenDoc>,
    pub active: Option<usize>,
    pub untitled_counter: usize,
    /// Non-active session files still waiting for their background load.
    deferred_docs: HashMap<u64, DeferredDoc>,
    next_deferred_token: u64,
    /// Bounded most-recently-closed editor history for Reopen Closed Editor.
    closed_editors: Vec<ClosedEditor>,
    /// Bounded Go Back / Go Forward navigation stack.
    navigation: navigation::NavigationHistory,
    /// Bumped whenever Cursor Undo/Redo applies a state so enclosing input
    /// wrappers do not record the restored state as a new transition.
    cursor_history_epoch: u64,
    /// True while Save All is prompting Save As for dirty untitled buffers.
    pending_save_all: bool,
    /// Startup work (LSP/exthost) and background hydration wait for the first
    /// frame so the window paints with the active document immediately.
    first_paint_done: bool,
    first_paint_scheduled: bool,
    /// Tracks the initial extension-host document sync already performed by
    /// the Ready handler so the first render after readiness does not repeat it.
    exthost_ready_synced: bool,

    pub zen_mode: bool,
    pub sidebar: SidebarView,
    pub sidebar_visible: bool,
    /// Resizable sidebar width and bottom-panel height in logical pixels.
    pub sidebar_w: f32,
    pub panel_h: f32,
    pub resize_drag: Option<ResizeDrag>,
    pub tab_drag: Option<TabDrag>,
    tab_bar_rects: Vec<TabRect>,
    tab_rects: Vec<(usize, usize, TabRect)>,
    /// Active editor whose tab should be revealed in a horizontally scrolled
    /// tab strip on the next render. Kept as a one-shot request so idle frames
    /// do not query layout bounds.
    pub tab_scroll_pending: Option<(usize, usize)>,
    tab_scroll_retry: u8,
    last_active_tab: Option<(usize, usize)>,
    pub focus: FocusArea,
    pub overlay: Overlay,
    /// Target file for the active Reopen Editor With picker.
    pub(super) reopen_with_path: Option<PathBuf>,
    pub menu: Option<CommandGroup>,
    /// Editor group tab "..." menu: (group, x, y).
    pub editor_tab_menu: Option<(usize, f32, f32)>,
    /// Expanded submenus inside the editor tab overflow menu.
    pub editor_tab_menu_submenus: Vec<String>,
    /// Editor/Explorer right-click context menu.
    pub context_menu: Option<ContextMenuState>,
    /// Target metadata for the active Explorer new/rename input prompt.
    explorer_prompt: Option<ExplorerPrompt>,
    /// Target metadata for File: Duplicate/Rename active file prompts.
    active_file_prompt: Option<ActiveFilePrompt>,
    /// Explorer tree multi-selection. `workspace.selected` stays the primary
    /// focused row; ordering is resolved against visible rows on use.
    pub explorer_selection: Vec<PathBuf>,
    /// Anchor row for Shift-click range selection in the Explorer tree.
    pub explorer_selection_anchor: Option<PathBuf>,
    /// Cut/copied Explorer entries waiting for Paste (or cancel-cut).
    pub explorer_clipboard: Option<ExplorerClipboard>,
    /// Pointer drag of Explorer rows for move/copy drops on folder rows.
    pub explorer_drag: Option<ExplorerDrag>,
    explorer_row_rects: Vec<ExplorerRowRect>,
    explorer_drag_suppress_click: bool,
    pub find: FindState,
    pub terminal_search: TerminalSearchState,
    pub dragging: bool,

    pub search_query: String,
    pub search_results: Vec<SearchHit>,
    pub search_searched: bool,
    pub search_running: bool,
    pub search_case_sensitive: bool,
    pub search_whole_word: bool,
    pub search_regex: bool,
    pub search_include: String,
    pub search_exclude: String,
    pub search_error: Option<String>,
    pub search_field: SearchField,
    pub search_replace: String,
    pub search_replace_open: bool,
    pub search_preserve_case: bool,
    pub search_replacing: bool,
    search_generation: u64,
    search_token: Arc<std::sync::atomic::AtomicU64>,
    search_scheduler: Option<SearchScheduler>,
    search_files_cache: Option<(u64, Arc<Vec<PathBuf>>)>,
    search_replace_generation: u64,
    search_replace_token: Arc<std::sync::atomic::AtomicU64>,
    search_replace_scheduler: Option<ReplaceScheduler>,

    pub status_message: Option<String>,
    pub notifications: Vec<ExtToastNotification>,
    notification_counter: u64,
    /// Bounded notification history, filters and persisted mute choices.
    pub notification_center: NotificationCenter,
    pub ext_quick_pick: Option<ExtQuickPickRequest>,
    pub ext_input_request: Option<i64>,

    pub settings: Settings,
    pub config_dir: PathBuf,
    pub keymap: Keymap,
    keymap_user_bindings: Vec<ExtensionKeybinding>,
    keymap_user_warnings: Vec<String>,
    pub pending_chords: Vec<Chord>,
    session_dirty: bool,
    session_saver: DebouncedWriter,

    pub lsp_clients: HashMap<Language, LspClient>,
    lsp_spawning: HashSet<Language>,
    lsp_failed: HashSet<Language>,
    /// Documents for which didOpen was sent to the language server, keyed by
    /// language and canonicalized path, storing the last synced version.
    lsp_open_docs: HashMap<(Language, PathBuf), u64>,
    /// Invalidates in-flight workspace-edit workers when LSP state is torn down.
    lsp_workspace_edit_generation: u64,
    pub diagnostics: HashMap<PathBuf, Vec<Diagnostic>>,
    pub completion: Option<CompletionState>,
    pub inline_completion: Option<InlineCompletionState>,
    inline_generation: u64,
    inline_auto_pending: bool,
    inline_activity: Option<InlineActivitySnapshot>,
    pub hover: Option<HoverState>,
    /// Generation counter used to cancel debounced mouse-hover requests.
    hover_generation: u64,
    /// Mouse-hover request waiting for its debounce delay to elapse.
    hover_pending: Option<(PathBuf, Position)>,
    /// Most recent hover request sent to a provider; stale responses for a
    /// different position are discarded.
    hover_requested: Option<(PathBuf, Position)>,
    /// Set after typing to request completion once document sync has run.
    auto_completion_pending: bool,
    /// Non-word trigger character that queued the pending auto completion.
    auto_completion_trigger_char: Option<char>,
    /// Monotonic completion popup id; stale resolve responses are discarded.
    completion_generation: u64,
    /// Set when an incomplete completion list should be refreshed after the
    /// next document sync.
    completion_refresh_pending: bool,
    workspace_symbol_generation: u64,
    workspace_symbol_pending: usize,
    workspace_symbol_results: Vec<crate::services::lsp::SymbolItem>,
    pub signature_help: Option<SignatureHelpState>,
    signature_help_pending: bool,
    signature_help_pending_trigger: Option<(u32, Option<char>)>,
    pub lsp_output: Vec<String>,
    /// Per-channel Output panel buffers (default "Extension Host" first).
    pub output_channels: Vec<OutputChannel>,
    pub active_output_channel: String,
    pub output_filter: String,
    pub output_level_filter: OutputLevelFilter,
    pub output_timestamps: bool,
    pub output_word_wrap: bool,
    pub output_scroll_locked: bool,
    pub output_channel_menu_open: bool,
    formatting_before_save: bool,
    highlight_requested: Option<(PathBuf, u64, Position)>,
    link_requested: Option<(PathBuf, u64)>,
    linked_editing_requested: Option<(PathBuf, u64, Position)>,
    on_type_pending: Option<(PathBuf, u64, char)>,
    color_requested: Option<(PathBuf, u64)>,
    fold_ranges_requested: Option<(PathBuf, u64)>,
    /// Version keyed direct-LSP semantic-tokens request for the active doc.
    lsp_semantic_tokens_requested: Option<(PathBuf, u64)>,
    lsp_inlay_hints_requested: Option<(PathBuf, u64)>,
    lsp_code_lenses_requested: Option<(PathBuf, u64)>,
    pub(super) selection_chain: Option<SelectionChainState>,
    selection_pending: Option<SelectionPendingState>,
    pub symbols: Vec<crate::services::lsp::SymbolItem>,
    pub references: Vec<crate::services::lsp::LspLocation>,
    /// Bounded cache of lazily read reference-line previews for the palette.
    line_preview_cache: HashMap<PathBuf, Vec<(usize, String)>>,
    pub code_actions: Vec<crate::services::lsp::CodeAction>,
    pub hierarchy: Option<HierarchyState>,
    hierarchy_generation: u64,
    hierarchy_pending: Option<HierarchyPending>,
    rename_target: Option<(PathBuf, Language, crate::services::lsp::LspPosition)>,
    autosave_scheduler: Option<AutosaveScheduler>,
    autosave_seen: HashMap<PathBuf, u64>,
    focus_was_editor: bool,
    hot_exit_scheduler: Option<HotExitScheduler>,

    pub panel_visible: bool,
    pub panel_maximized: bool,
    pub panel_h_restore: f32,
    pub panel_tab: PanelTab,
    pub terminal: Option<TerminalView>,
    /// Name of the configured terminal profile backing the primary terminal.
    pub terminal_profile_name: Option<String>,
    pub ext_terminal_id: Option<String>,
    pub ext_terminal_name: Option<String>,
    pub ext_terminals: Vec<ExtTerminal>,
    pub task_execution_id: Option<String>,
    pub task_label: Option<String>,
    pub task_is_background: bool,
    pub task_is_custom: bool,
    pub task_terminals: Vec<TaskTerminal>,
    pub task_diagnostics: HashMap<PathBuf, Vec<Diagnostic>>,
    /// Cached `(errors, warnings)` counts derived from LSP and task
    /// diagnostics; invalidated whenever either map changes. Uses interior
    /// mutability so `workspace_diagnostic_counts(&self)` keeps its public
    /// read-only signature while the status bar still hits the cache.
    diagnostic_counts_cache: std::cell::Cell<Option<(usize, usize)>>,
    pub task_problem_matcher: Option<crate::model::task::TaskProblemMatcherSet>,
    terminal_generation: u64,

    watcher: Option<FileWatcher>,
    watcher_root: Option<PathBuf>,
    watcher_generation: u64,
    watcher_failures: u32,
    watcher_retry_root: Option<PathBuf>,
    watcher_retry_after: Option<Instant>,

    pub git_status: GitStatus,
    pub git_branches: Vec<String>,
    pub scm_amend: bool,
    pub scm_more_open: bool,
    pub scm_more_submenus: Vec<String>,
    pub scm_message: String,
    /// Collapsed SCM folder rows keyed by `"{group_id}:{relative_folder_path}"`.
    pub scm_collapsed_folders: HashSet<String>,
    git_root: Option<PathBuf>,
    git_generation: u64,
    git_action_generation: u64,

    pub exthost: Option<ExtensionHost>,
    exthost_root: Option<PathBuf>,
    pub exthost_ready: bool,
    /// Explicit extension root from `--extensions-dir`; `None` uses the
    /// per-user config dir plus VS Code's extension directories.
    pub extensions_dir: Option<PathBuf>,
    /// `--disable-extensions`: do not start the extension host.
    pub disable_extensions: bool,
    /// `--disable-extension ID` ids disabled for this session only.
    pub disabled_extensions_cli: Vec<String>,
    pub extensions: Vec<ExtensionInfo>,
    pub ext_commands: Vec<CommandContribution>,
    pub ext_status_items: std::collections::BTreeMap<String, ExtStatusItem>,
    pub ext_menu: Option<String>,
    pub ext_search_query: String,
    pub ext_marketplace_results: Vec<MarketplaceExtension>,
    pub ext_marketplace_loading: bool,
    pub ext_marketplace_error: Option<String>,
    ext_marketplace_scheduler: Option<extensions::MarketplaceSearchScheduler>,
    pub ext_pending_installs: HashSet<String>,
    pub marketplace_base_url: String,
    ext_search_generation: u64,
    ext_install_counter: u64,
    pub ext_views: Vec<ViewContribution>,
    pub ext_view_containers: Vec<ViewContainerContribution>,
    /// Explicit user collapse toggles for contributed views; absent entries
    /// use the manifest `visibility` and built-in container defaults.
    pub ext_view_collapsed: HashMap<String, bool>,
    /// Registered custom glyphs keyed by extension id and icon id.
    ext_custom_icons: icons::CustomIconMap,
    pub ext_sidebar_container: String,
    pub ext_panel_container: Option<String>,
    pub ext_secondary_container: Option<String>,
    /// Last explicitly focused contributed view. Built-in viewlets and
    /// visibility are resolved dynamically in `resolve_focused_view`.
    pub focused_view: Option<String>,
    /// View-title overflow (`...`) menu when opened.
    pub ext_view_menu: Option<ExtViewMenuState>,
    /// Builtin or extension command (with optional command-URI arguments)
    /// queued by extension UI (welcome links, view actions) to run on the next
    /// frame where `Window` is available.
    pub(super) pending_view_command: Option<(String, Vec<Value>)>,
    /// `vscode://`/`command:` deep links queued during startup or from UI and
    /// applied on the next render frame.
    pub(super) pending_uris: Vec<crate::model::uri::UriTarget>,
    /// Dynamic context keys set by extensions through `setContext`.
    pub ext_context_keys: HashMap<String, Value>,
    pub ext_progress: BTreeMap<i64, ExtProgressState>,
    pub ext_notifications: Vec<ExtNotification>,
    pub ext_tree: BTreeMap<String, ExtTreeViewState>,
    pub ext_webviews: BTreeMap<String, ExtWebviewPanel>,
    pub ext_webview_views: BTreeMap<String, ExtWebviewViewState>,
    pub active_webview: Option<String>,
    /// Bumped whenever `extensions` is replaced or cleared so cached
    /// custom-editor availability is invalidated.
    extensions_revision: u64,
    /// One-entry cache for `activeEditorAvailableEditorIds` keyed by
    /// `(extensions_revision, active_path)` to avoid compiling selector globs
    /// on every key event.
    active_editor_ids_cache: std::cell::RefCell<Option<(u64, PathBuf, String)>>,
    ext_open_docs: HashMap<PathBuf, u64>,
    ext_active: Option<PathBuf>,
    ext_active_selection: Option<crate::services::exthost::ExtSelection>,
    ext_clipboard: Vec<ExtClipboardOp>,
    pub chat_sidebar_visible: bool,
    pub chat_sidebar_w: f32,
    pub chat_messages: Vec<ChatMessage>,
    pub chat_input: String,
    pub chat_participant: Option<String>,
    pub chat_participant_menu_open: bool,
    pub chat_active_request: Option<i64>,
    pub chat_sessions: Vec<ChatSession>,
    pub chat_active_session_id: u64,
    pub chat_session_counter: u64,
    pub chat_history_open: bool,
    pub chat_history_query: String,
    pub chat_mode: ChatMode,
    pub chat_model: String,
    pub chat_mode_menu_open: bool,
    pub chat_model_menu_open: bool,
    pub chat_context: Vec<ChatContextItem>,
    /// Editor inline chat session, fully separate from panel chat state.
    pub inline_chat: InlineChatState,
    /// Bounded recent inline request ids so late extension events after
    /// done/cancel/close are swallowed instead of routed to panel chat.
    inline_chat_request_ids: Vec<i64>,
    ext_request_counter: i64,
    /// Transient "Running extension command" status keyed by request id.
    ext_command_status: Option<(i64, String)>,
    ext_tree_request_counter: i64,
    pub(super) ext_lang_pending: HashMap<i64, crate::services::lsp::LspRequestTag>,
    ext_inline_pending: HashMap<i64, extensions::ExtInlinePending>,
    pub ext_debug_config_request: Option<i64>,
    pub ext_language_pending: HashMap<i64, ExtLanguagePending>,

    /// Built-in and extension-contributed themes.
    pub builtin_color_themes: Vec<ColorTheme>,
    pub extension_color_themes: Vec<ColorTheme>,
    pub builtin_icon_themes: Vec<IconTheme>,
    pub extension_icon_themes: Vec<IconTheme>,
    pub active_color_theme: ColorTheme,
    pub active_icon_theme: IconTheme,
    pub theme_css: String,
    /// Parsed theme CSS declarations whose values are shared Arcs, so passing
    /// them to BUI every frame avoids re-parsing the theme CSS block.
    pub theme_decls: Vec<blenderui::css::Decl>,
    /// Temporary theme shown while hovering a palette row (not persisted).
    pub preview_color_theme: Option<ColorTheme>,
    pub preview_icon_theme: Option<IconTheme>,
    /// Parsed declarations and the theme they belong to for the palette
    /// preview; refreshed only when the preview theme changes.
    preview_theme_decls: Arc<[blenderui::css::Decl]>,
    preview_theme_key: Option<ColorTheme>,
    /// Cached window title and the borrowed state it was built from.
    title_cache: WindowTitleCache,
    pub split: Option<EditorSplit>,
    /// Debugger state: launch configs, breakpoints, DAP session and views.
    pub debug: DebugState,
    /// Global / workspace extension enable-disable state.
    pub extension_state: ExtensionState,

    /// Graphical Settings editor tab (VS Code-style full page).
    pub settings_open: bool,
    pub settings_query: String,
    pub settings_scope: SettingsScope,

    /// Graphical Keyboard Shortcuts editor tab.
    pub keybindings_open: bool,
    pub keybindings_query: String,
    pub keybinding_recording: Option<KeybindingRecording>,

    /// Side-by-side/inline diff and three-way merge editor tabs.
    pub diff_editor: Option<DiffEditorState>,
    pub merge_editor: Option<MergeEditorState>,

    pub geom: Geom,
    pub char_w: f32,
    pub char_measured: bool,
    probe_attempts: u8,
    pub gutter_w: f32,
}

impl Workbench {
    pub fn new(initial: Option<&Path>) -> Self {
        Self::new_with_config(initial, None)
    }

    /// Create a workbench with an explicit config dir (settings, keybindings,
    /// sessions). `None` uses the user's config dir. Tests pass a temp dir.
    pub fn new_with_config(initial: Option<&Path>, config: Option<PathBuf>) -> Self {
        let config_dir = config.unwrap_or_else(config_dir);
        // Resolve relative CLI paths once against the cwd so workspace
        // settings can be loaded before the folder is opened.
        let resolved_initial = initial.map(|path| {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(path))
                    .unwrap_or_else(|_| path.to_path_buf())
            }
        });
        let explicit_file = resolved_initial.as_deref().is_some_and(|p| p.is_file());
        let candidate = resolved_initial
            .as_deref()
            .and_then(|path| {
                if path.is_dir() {
                    Some(path.to_path_buf())
                } else if path.is_file() {
                    path.parent().map(|p| p.to_path_buf())
                } else {
                    None
                }
            })
            .map(|path| path.canonicalize().unwrap_or(path));
        let (settings, mut settings_warnings) =
            Settings::load(&config_dir, candidate.as_deref());
        let (keymap_user_bindings, keymap_user_warnings) =
            Self::parse_user_keybindings(&user_keybindings_path(&config_dir));
        let mut keymap = Keymap::with_defaults();
        let mut keymap_init_warnings = keymap_user_warnings.clone();
        keymap_init_warnings.extend(keymap.load_extension_bindings(&keymap_user_bindings));
        let notification_center = NotificationCenter::load(&config_dir);
        let mut wb = Workbench {
            workspace: Workspace::new(),
            docs: Vec::new(),
            active: None,
            untitled_counter: 0,
            deferred_docs: HashMap::new(),
            next_deferred_token: 1,
            closed_editors: Vec::new(),
            navigation: navigation::NavigationHistory::default(),
            cursor_history_epoch: 0,
            pending_save_all: false,
            first_paint_done: false,
            first_paint_scheduled: false,
            exthost_ready_synced: false,
            zen_mode: false,
            sidebar: SidebarView::Explorer,
            sidebar_visible: true,
            sidebar_w: SIDEBAR_W,
            panel_h: PANEL_H,
            resize_drag: None,
            tab_drag: None,
            tab_bar_rects: Vec::new(),
            tab_rects: Vec::new(),
            tab_scroll_pending: None,
            tab_scroll_retry: 0,
            last_active_tab: None,
            focus: FocusArea::Editor,
            overlay: Overlay::None,
            reopen_with_path: None,
            menu: None,
            editor_tab_menu: None,
            editor_tab_menu_submenus: Vec::new(),
            context_menu: None,
            explorer_prompt: None,
            active_file_prompt: None,
            explorer_selection: Vec::new(),
            explorer_selection_anchor: None,
            explorer_clipboard: None,
            explorer_drag: None,
            explorer_row_rects: Vec::new(),
            explorer_drag_suppress_click: false,
            find: FindState::default(),
            terminal_search: TerminalSearchState::default(),
            dragging: false,
            search_query: String::new(),
            search_results: Vec::new(),
            search_searched: false,
            search_running: false,
            search_case_sensitive: false,
            search_whole_word: false,
            search_regex: false,
            search_include: String::new(),
            search_exclude: String::new(),
            search_error: None,
            search_field: SearchField::Query,
            search_replace: String::new(),
            search_replace_open: false,
            search_preserve_case: false,
            search_replacing: false,
            search_generation: 0,
            search_token: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            search_scheduler: None,
            search_files_cache: None,
            search_replace_generation: 0,
            search_replace_token: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            search_replace_scheduler: None,
            status_message: None,
            notifications: Vec::new(),
            notification_counter: 0,
            notification_center,
            ext_quick_pick: None,
            ext_input_request: None,
            settings,
            config_dir: config_dir.clone(),
            keymap,
            keymap_user_bindings,
            keymap_user_warnings,
            pending_chords: Vec::new(),
            session_dirty: false,
            session_saver: DebouncedWriter::new(),
            lsp_clients: HashMap::new(),
            lsp_spawning: HashSet::new(),
            lsp_failed: HashSet::new(),
            lsp_open_docs: HashMap::new(),
            lsp_workspace_edit_generation: 0,
            diagnostics: HashMap::new(),
            diagnostic_counts_cache: std::cell::Cell::new(None),
            completion: None,
            inline_completion: None,
            inline_generation: 0,
            inline_auto_pending: false,
            inline_activity: None,
            hover: None,
            hover_generation: 0,
            hover_pending: None,
            hover_requested: None,
            auto_completion_pending: false,
            auto_completion_trigger_char: None,
            completion_generation: 0,
            completion_refresh_pending: false,
            workspace_symbol_generation: 0,
            workspace_symbol_pending: 0,
            workspace_symbol_results: Vec::new(),
            signature_help: None,
            signature_help_pending: false,
            signature_help_pending_trigger: None,
            lsp_output: Vec::new(),
            output_channels: vec![OutputChannel::new(DEFAULT_OUTPUT_CHANNEL)],
            active_output_channel: DEFAULT_OUTPUT_CHANNEL.to_string(),
            output_filter: String::new(),
            output_level_filter: OutputLevelFilter::All,
            output_timestamps: false,
            output_word_wrap: false,
            output_scroll_locked: false,
            output_channel_menu_open: false,
            formatting_before_save: false,
            highlight_requested: None,
            link_requested: None,
            linked_editing_requested: None,
            on_type_pending: None,
            color_requested: None,
            fold_ranges_requested: None,
            lsp_semantic_tokens_requested: None,
            lsp_inlay_hints_requested: None,
            lsp_code_lenses_requested: None,
            selection_chain: None,
            selection_pending: None,
            symbols: Vec::new(),
            references: Vec::new(),
            line_preview_cache: HashMap::new(),
            code_actions: Vec::new(),
            hierarchy: None,
            hierarchy_generation: 0,
            hierarchy_pending: None,
            rename_target: None,
            autosave_scheduler: None,
            autosave_seen: HashMap::new(),
            focus_was_editor: true,
            hot_exit_scheduler: None,
            panel_visible: false,
            panel_maximized: false,
            panel_h_restore: PANEL_H,
            panel_tab: PanelTab::Output,
            terminal: None,
            terminal_profile_name: None,
            ext_terminal_id: None,
            ext_terminal_name: None,
            ext_terminals: Vec::new(),
            task_execution_id: None,
            task_label: None,
            task_is_background: false,
            task_is_custom: false,
            task_terminals: Vec::new(),
            task_diagnostics: HashMap::new(),
            task_problem_matcher: None,
            terminal_generation: 0,
            watcher: None,
            watcher_root: None,
            watcher_generation: 0,
            watcher_failures: 0,
            watcher_retry_root: None,
            watcher_retry_after: None,
            git_status: GitStatus::default(),
            git_branches: Vec::new(),
            scm_amend: false,
            scm_more_open: false,
            scm_more_submenus: Vec::new(),
            scm_message: String::new(),
            scm_collapsed_folders: HashSet::new(),
            git_root: None,
            git_generation: 0,
            git_action_generation: 0,
            exthost: None,
            exthost_root: None,
            exthost_ready: false,
            extensions_dir: None,
            disable_extensions: false,
            disabled_extensions_cli: Vec::new(),
            extensions: Vec::new(),
            ext_commands: Vec::new(),
            ext_status_items: std::collections::BTreeMap::new(),
            ext_menu: None,
            ext_search_query: String::new(),
            ext_marketplace_results: Vec::new(),
            ext_marketplace_loading: false,
            ext_marketplace_error: None,
            ext_marketplace_scheduler: None,
            ext_pending_installs: HashSet::new(),
            marketplace_base_url: crate::services::marketplace::default_base_url(),
            ext_search_generation: 0,
            ext_install_counter: 0,
            ext_views: Vec::new(),
            ext_view_containers: Vec::new(),
            ext_view_collapsed: HashMap::new(),
            ext_custom_icons: HashMap::new(),
            ext_sidebar_container: String::new(),
            ext_panel_container: None,
            ext_secondary_container: None,
            focused_view: None,
            pending_view_command: None,
            pending_uris: Vec::new(),
            ext_view_menu: None,
            ext_context_keys: HashMap::new(),
            ext_progress: BTreeMap::new(),
            ext_notifications: Vec::new(),
            ext_tree: BTreeMap::new(),
            ext_webviews: BTreeMap::new(),
            ext_webview_views: BTreeMap::new(),
            active_webview: None,
            extensions_revision: 0,
            active_editor_ids_cache: std::cell::RefCell::new(None),
            ext_open_docs: HashMap::new(),
            ext_active: None,
            ext_active_selection: None,
            ext_clipboard: Vec::new(),
            chat_sidebar_visible: false,
            chat_sidebar_w: CHAT_SIDEBAR_W,
            chat_messages: Vec::new(),
            chat_input: String::new(),
            chat_participant: None,
            chat_participant_menu_open: false,
            chat_active_request: None,
            chat_sessions: Vec::new(),
            chat_active_session_id: 1,
            chat_session_counter: 1,
            chat_history_open: false,
            chat_history_query: String::new(),
            chat_mode: ChatMode::Ask,
            chat_model: "Auto".to_string(),
            chat_mode_menu_open: false,
            chat_model_menu_open: false,
            chat_context: Vec::new(),
            inline_chat: InlineChatState::default(),
            inline_chat_request_ids: Vec::new(),
            ext_request_counter: 0,
            ext_command_status: None,
            ext_tree_request_counter: 0,
            ext_lang_pending: HashMap::new(),
            ext_inline_pending: HashMap::new(),
            ext_debug_config_request: None,
            ext_language_pending: HashMap::new(),
            builtin_color_themes: crate::model::theme::builtin_color_themes(),
            extension_color_themes: Vec::new(),
            builtin_icon_themes: crate::model::theme::builtin_icon_themes(),
            extension_icon_themes: Vec::new(),
            active_color_theme: crate::model::theme::builtin_color_themes()
                .into_iter()
                .next()
                .expect("built-in color themes"),
            active_icon_theme: crate::model::theme::builtin_icon_themes()
                .into_iter()
                .next()
                .expect("built-in icon themes"),
            theme_css: String::new(),
            theme_decls: Vec::new(),
            preview_color_theme: None,
            preview_icon_theme: None,
            preview_theme_decls: Arc::from(Vec::<blenderui::css::Decl>::new()),
            preview_theme_key: None,
            title_cache: WindowTitleCache::default(),
            split: None,
            debug: DebugState::default(),
            extension_state: ExtensionState::default(),
            settings_open: false,
            settings_query: String::new(),
            settings_scope: SettingsScope::User,
            keybindings_open: false,
            keybindings_query: String::new(),
            keybinding_recording: None,
            diff_editor: None,
            merge_editor: None,
            geom: Geom::default(),
            char_w: DEFAULT_CHAR_W,
            char_measured: false,
            probe_attempts: 0,
            gutter_w: 52.0,
        };
        if let Some(root) = candidate.clone() {
            let _ = wb
                .workspace
                .open_with_excludes(root, &wb.settings.files_exclude);
        }
        // If the folder failed to open (or resolved differently) load settings
        // once more against the actual root and replace the earlier warnings
        // so user-layer diagnostics are not duplicated.
        if wb.workspace.root != candidate {
            let (actual_settings, actual_warnings) =
                Settings::load(&config_dir, wb.workspace.root.as_deref());
            wb.settings = actual_settings;
            settings_warnings = actual_warnings;
        }
        if wb.workspace.set_excludes(&wb.settings.files_exclude) {
            wb.workspace.reload();
        }
        wb.extension_state =
            ExtensionState::load(&config_dir, wb.workspace.root.as_deref());
        wb.apply_theme_state();
        let session_state = load_session(&config_dir, wb.workspace.root.as_deref());
        if !explicit_file && wb.workspace.root.is_some() {
            wb.restore_session(session_state.as_ref());
        }
        if explicit_file {
            if let Some(path) = resolved_initial.as_deref() {
                wb.load_file(path);
            }
        }
        let mut warnings = settings_warnings;
        warnings.extend(keymap_init_warnings);
        if !warnings.is_empty() {
            wb.status_message = Some(format!("Config: {}", warnings.join("; ")));
        }
        wb.refresh_launch_configs();
        wb.restore_debug_breakpoints_from(session_state.as_ref());
        wb
    }

    pub fn active_doc(&self) -> Option<&OpenDoc> {
        self.active.and_then(|i| self.docs.get(i))
    }

    pub fn active_doc_mut(&mut self) -> Option<&mut OpenDoc> {
        let i = self.active?;
        self.docs.get_mut(i)
    }

    // ---- deferred session restore -----------------------------------------

    fn forget_deferred_doc(&mut self, idx: usize) {
        if let Some(token) = self.docs.get(idx).and_then(|o| o.restore_token) {
            self.deferred_docs.remove(&token);
        }
    }

    fn deferred_placeholder(
        &mut self,
        path: &Path,
        anchor: Position,
        cursor: Position,
        scroll_x: f32,
        scroll_y: f32,
        folds: Vec<usize>,
        backup_path: Option<PathBuf>,
    ) -> OpenDoc {
        let token = self.next_deferred_token;
        self.next_deferred_token = self.next_deferred_token.wrapping_add(1);
        self.deferred_docs.insert(
            token,
            DeferredDoc {
                path: path.to_path_buf(),
                anchor,
                cursor,
                scroll_x,
                scroll_y,
                folds: folds.clone(),
                backup_path,
            },
        );
        let mut open = OpenDoc::placeholder(path.to_path_buf(), token, scroll_x, scroll_y);
        open.folds = folds.into_iter().collect();
        open
    }

    /// Load a deferred placeholder synchronously because the user is about to
    /// view or save it. Returns false when the document could not be opened
    /// and its placeholder was removed.
    fn ensure_doc_hydrated(&mut self, idx: usize) -> bool {
        if idx >= self.docs.len() {
            return false;
        }
        let Some(token) = self.docs[idx].restore_token else {
            return true;
        };
        let Some(meta) = self.deferred_docs.remove(&token) else {
            self.remove_doc_everywhere(idx);
            return false;
        };
        match load_restored_document(&meta.path, meta.backup_path.as_deref()) {
            Ok(doc) => {
                self.install_hydrated_doc(idx, token, &meta, doc);
                true
            }
            Err(e) => {
                self.drop_placeholder_doc(idx, token, &meta, &e.to_string());
                false
            }
        }
    }

    fn install_hydrated_doc(
        &mut self,
        idx: usize,
        token: u64,
        meta: &DeferredDoc,
        doc: TextDocument,
    ) {
        if self.docs.get(idx).and_then(|o| o.restore_token) != Some(token) {
            return;
        }
        let lang = self.docs[idx].doc.language;
        let lsp_active = self.lsp_clients.contains_key(&lang);
        if lsp_active {
            self.lsp_did_close(&meta.path, lang);
        }
        if self.ext_open_docs.contains_key(&meta.path) {
            if let Some(host) = &self.exthost {
                host.did_close(meta.path.clone());
            }
            self.ext_open_docs.remove(&meta.path);
            if self.ext_active.as_deref() == Some(meta.path.as_path()) {
                self.ext_active = None;
                self.ext_active_selection = None;
            }
        }
        let mut open = OpenDoc::restored(
            doc,
            meta.anchor,
            meta.cursor,
            meta.scroll_x,
            meta.scroll_y,
            None,
        );
        open.folds = meta.folds.iter().copied().collect();
        open.wrap_key = None;
        open.backup_version = open.doc.dirty.then_some(open.doc.version);
        // Preserve tab pin/preview flags set when the placeholder was created.
        if let Some(existing) = self.docs.get(idx) {
            open.pinned = existing.pinned;
            open.preview = existing.preview;
        }
        self.docs[idx] = open;
        if lsp_active {
            self.lsp_did_open(idx);
        }
    }

    fn drop_placeholder_doc(
        &mut self,
        idx: usize,
        token: u64,
        meta: &DeferredDoc,
        error: &str,
    ) {
        if self.docs.get(idx).and_then(|o| o.restore_token) != Some(token) {
            return;
        }
        let lang = self.docs[idx].doc.language;
        if self.lsp_clients.contains_key(&lang) {
            self.lsp_did_close(&meta.path, lang);
        }
        if self.ext_open_docs.contains_key(&meta.path) {
            if let Some(host) = &self.exthost {
                host.did_close(meta.path.clone());
            }
            self.ext_open_docs.remove(&meta.path);
            if self.ext_active.as_deref() == Some(meta.path.as_path()) {
                self.ext_active = None;
                self.ext_active_selection = None;
            }
        }
        self.remove_doc_everywhere(idx);
        self.status_message = Some(format!("Cannot open {}: {error}", meta.path.display()));
        self.schedule_session_save();
    }

    /// Remove one document and remap every editor group around its slot,
    /// collapsing groups that no longer have tabs.
    fn remove_doc_everywhere(&mut self, idx: usize) {
        if idx >= self.docs.len() {
            return;
        }
        if self.inline_chat.open
            && self.inline_chat.doc_path.as_ref() == self.inline_doc_key(idx).as_ref()
        {
            self.close_inline_chat_state();
        }
        self.forget_deferred_doc(idx);
        self.clear_doc_backup(idx);
        self.docs.remove(idx);
        let old_active = self.active;
        if let Some(mut split) = self.split.take() {
            let mut empty_groups = Vec::new();
            for (gi, group) in split.groups.iter_mut().enumerate() {
                let pos = group.tabs.iter().position(|&i| i == idx);
                group.tabs.retain(|&i| i != idx);
                for tab in &mut group.tabs {
                    if *tab > idx {
                        *tab -= 1;
                    }
                }
                group.active = match group.active {
                    Some(a) if a == idx => pos
                        .and_then(|p| {
                            group
                                .tabs
                                .get(p.min(group.tabs.len().saturating_sub(1)))
                                .copied()
                        })
                        .or_else(|| group.tabs.last().copied()),
                    Some(a) if a > idx => Some(a - 1),
                    other => other.filter(|&i| i < self.docs.len()),
                };
                if group.tabs.is_empty() {
                    empty_groups.push(gi);
                }
            }
            for gi in empty_groups.into_iter().rev() {
                split.remove_group_at(gi);
            }
            let active_group = split.active_group.min(split.groups.len().saturating_sub(1));
            split.active_group = active_group;
            let group_active = split
                .groups
                .get(active_group)
                .and_then(|g| g.active.or_else(|| g.tabs.first().copied()))
                .filter(|&i| i < self.docs.len());
            let new_active = match old_active {
                Some(a) if a < idx => Some(a),
                Some(a) if a > idx => Some(a - 1),
                _ => group_active,
            }
            .filter(|&i| i < self.docs.len());
            if split.groups.len() <= 1 {
                let remaining = split
                    .groups
                    .first()
                    .and_then(|g| g.active.or_else(|| g.tabs.first().copied()))
                    .filter(|&i| i < self.docs.len());
                self.active = remaining.or(new_active);
                self.split = None;
            } else {
                if let Some(a) = new_active {
                    split.set_active(active_group, Some(a));
                } else {
                    split.sync_legacy();
                }
                split.active_group = split.active_group.min(split.groups.len() - 1);
                self.active = new_active.or_else(|| {
                    split
                        .groups
                        .get(split.active_group)
                        .and_then(|g| g.active.or_else(|| g.tabs.first().copied()))
                });
                self.split = Some(split);
            }
        } else {
            self.active = match old_active {
                None => None,
                Some(_) if self.docs.is_empty() => None,
                Some(a) if a > idx => Some(a - 1),
                Some(a) if a == idx => Some(idx.min(self.docs.len() - 1)),
                Some(a) => Some(a),
            };
        }
        if self.docs.is_empty() {
            self.active = None;
            self.split = None;
            self.find.open = false;
        }
        self.find.index = 0;
        self.tab_menu_reset();
        self.schedule_session_save();
    }

    fn start_deferred_hydration(&mut self, cx: &mut Context<Self>) {
        if self.deferred_docs.is_empty() {
            return;
        }
        let mut pending: Vec<(u64, PathBuf, Option<PathBuf>)> = self
            .deferred_docs
            .iter()
            .map(|(&token, meta)| (token, meta.path.clone(), meta.backup_path.clone()))
            .collect();
        pending.sort_unstable_by_key(|(token, _, _)| *token);
        let fallback = pending.clone();
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let spawned = std::thread::Builder::new()
            .name("bucode-hydrate".into())
            .spawn(move || {
                for (token, path, backup) in pending {
                    let result = load_restored_document(&path, backup.as_deref());
                    let sender = sender.clone();
                    let sent = sender.send(move |app| {
                        weak.update(app, |wb, cx| {
                            wb.on_deferred_doc_loaded(token, result, cx);
                        });
                    });
                    if !sent {
                        break;
                    }
                }
            });
        if spawned.is_err() {
            for (token, path, backup) in fallback {
                if self.deferred_docs.contains_key(&token) {
                    let result = load_restored_document(&path, backup.as_deref());
                    self.on_deferred_doc_loaded(token, result, cx);
                }
            }
        }
    }

    fn on_deferred_doc_loaded(
        &mut self,
        token: u64,
        result: std::io::Result<TextDocument>,
        cx: &mut Context<Self>,
    ) {
        let Some(meta) = self.deferred_docs.remove(&token) else {
            return;
        };
        let Some(idx) = self
            .docs
            .iter()
            .position(|o| o.restore_token == Some(token))
        else {
            return;
        };
        if self.docs[idx].doc.path.as_deref() != Some(meta.path.as_path()) {
            return;
        }
        match result {
            Ok(doc) => self.install_hydrated_doc(idx, token, &meta, doc),
            Err(e) => self.drop_placeholder_doc(idx, token, &meta, &e.to_string()),
        }
        cx.notify();
    }

    /// Kick off deferred session hydration once the first frame has been
    /// submitted. The job runs before the next render flush, so the window
    /// paints the active document without waiting for background file I/O.
    fn schedule_first_paint(&mut self, cx: &mut Context<Self>) {
        if self.first_paint_done || self.first_paint_scheduled {
            return;
        }
        self.first_paint_scheduled = true;
        let weak = cx.weak_entity();
        cx.ui_sender().send(move |app| {
            weak.update(app, |wb, cx| {
                wb.first_paint_scheduled = false;
                wb.first_paint_done = true;
                wb.start_deferred_hydration(cx);
                cx.notify();
            });
        });
    }

    // ---- documents --------------------------------------------------------

    /// Loads a file into a permanent tab (or activates its existing tab).
    pub fn load_file(&mut self, path: &Path) {
        let _ = self.load_file_checked(path);
    }

    /// Loads a file into a preview tab (Explorer single-click, Quick Open).
    /// The preview is replaced by the next preview open and promoted on edit,
    /// pin, or a permanent open of the same file.
    pub fn load_file_preview(&mut self, path: &Path) {
        let _ = self.load_file_with_options(path, None, true);
    }

    /// Open CLI positional paths in order, keeping the last one active.
    pub fn open_startup_paths(&mut self, paths: &[PathBuf]) {
        for path in paths {
            if path.is_dir() {
                if self.workspace.root.as_deref() != Some(path.as_path()) {
                    if let Err(err) = self.workspace.open(path.clone()) {
                        self.status_message = Some(format!("Cannot open {}: {err}", path.display()));
                    } else {
                        self.schedule_session_save();
                    }
                }
            } else {
                self.load_file(path);
            }
        }
    }

    /// Open `path` and place the cursor at a 1-based line/column (used by
    /// `--goto` and other CLI integrations).
    pub fn open_file_at(&mut self, path: &Path, line: usize, column: Option<usize>) {
        if !self.load_file_checked(path) {
            return;
        }
        let line = line.max(1).saturating_sub(1);
        let column = column.unwrap_or(1).max(1).saturating_sub(1);
        if let Some(open) = self.active_doc_mut() {
            open.doc.set_cursor(Position::new(line, column), false);
        }
        self.ensure_cursor_visible();
    }

    /// Internal fallible file load used by Go Back / Go Forward so a missing
    /// target can be pruned without leaving a dangling history stop.
    fn load_file_checked(&mut self, path: &Path) -> bool {
        self.load_file_with_view_type(path, None)
    }

    /// Load a file with an optional explicit editor view type from
    /// `vscode.openWith`. `None` uses the default editor association,
    /// `"default"` forces the built-in text editor, and any other id opens
    /// that contributed custom editor.
    pub(super) fn load_file_with_view_type(
        &mut self,
        path: &Path,
        view_type: Option<&str>,
    ) -> bool {
        self.load_file_with_options(path, view_type, false)
    }

    fn load_file_with_options(
        &mut self,
        path: &Path,
        view_type: Option<&str>,
        preview: bool,
    ) -> bool {
        self.sync_navigation_location(navigation::NavReason::Normal);
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        match view_type.map(str::trim).filter(|value| !value.is_empty()) {
            Some(requested) if requested.eq_ignore_ascii_case("default") => {}
            Some(requested) => {
                return self.open_custom_editor_for_view_type(&path, requested);
            }
            None => {
                if self.open_custom_editor_for_path(&path) {
                    return true;
                }
            }
        }
        if let Some(i) = self
            .docs
            .iter()
            .position(|o| o.doc.path.as_deref() == Some(path.as_path()))
        {
            if self.ensure_doc_hydrated(i) {
                if let Some(other_group) = self.split.as_ref().and_then(|split| {
                    let active_group = split.active_group;
                    if split.tabs(active_group).contains(&i) {
                        None
                    } else {
                        (0..split.group_count())
                            .find(|&g| g != active_group && split.tabs(g).contains(&i))
                    }
                }) {
                    self.focus_editor_group(other_group);
                }
                let Some(i) = self
                    .docs
                    .iter()
                    .position(|o| o.doc.path.as_deref() == Some(path.as_path()))
                else {
                    return false;
                };
                if !preview && self.docs.get(i).is_some_and(|open| open.preview) {
                    self.docs[i].preview = false;
                }
                self.active = Some(i);
                self.active_webview = None;
                self.settings_open = false;
                self.keybindings_open = false;
                self.keybinding_recording = None;
                self.diff_editor = None;
                self.merge_editor = None;
                self.note_split_active();
                self.focus = FocusArea::Editor;
                self.find.index = 0;
                return true;
            }
        }
        match TextDocument::open(&path) {
            Ok(doc) => {
                let mut open = OpenDoc::fresh(doc, 0.0, 0.0, None);
                open.preview = preview;
                let idx = if let Some(idx) = preview
                    .then(|| self.replaceable_preview_doc())
                    .flatten()
                {
                    // Reuse the preview tab's slot so splits and tab order
                    // stay intact. Only replace when the old preview is
                    // confined to the active group; other groups keep it.
                    if let Some(old) = self.docs.get(idx) {
                        if let Some(old_path) = old.doc.path.clone() {
                            let lang = old.doc.language;
                            self.lsp_did_close(&old_path, lang);
                        }
                    }
                    self.forget_deferred_doc(idx);
                    self.clear_doc_backup(idx);
                    let old_untitled = self.docs[idx]
                        .untitled
                        .clone()
                        .filter(|_| self.docs[idx].doc.path.is_none());
                    self.docs[idx] = open;
                    if let Some(name) = old_untitled {
                        self.navigation.remove_untitled(&name);
                    }
                    idx
                } else {
                    let idx = self.docs.len();
                    self.docs.push(open);
                    idx
                };
                self.active = Some(idx);
                self.active_webview = None;
                self.settings_open = false;
                self.keybindings_open = false;
                self.keybinding_recording = None;
                self.diff_editor = None;
                self.merge_editor = None;
                self.note_split_active();
                self.focus = FocusArea::Editor;
                self.find.index = 0;
                self.workspace.reveal(&path);
                self.status_message = None;
                if !self.char_measured {
                    self.probe_attempts = 0;
                }
                self.schedule_session_save();
                true
            }
            Err(e) => {
                self.status_message = Some(format!("Cannot open {}: {}", path.display(), e));
                false
            }
        }
    }

    /// Slot of a non-pinned clean preview tab that a new preview open may
    /// reuse. In split mode the preview must live only in the active group so
    /// replacing it never changes another group's contents.
    fn replaceable_preview_doc(&self) -> Option<usize> {
        let eligible = |idx: usize| {
            self.docs.get(idx).is_some_and(|open| {
                open.preview
                    && !open.pinned
                    && !open.doc.dirty
                    && open.restore_token.is_none()
            })
        };
        if let Some(split) = self.split.as_ref() {
            let group = split.active_group.min(split.groups.len().saturating_sub(1));
            split.tabs(group).iter().copied().find(|&idx| {
                eligible(idx)
                    && (0..split.group_count())
                        .filter(|&g| split.tabs(g).contains(&idx))
                        .count()
                        == 1
            })
        } else {
            (0..self.docs.len()).find(|&idx| eligible(idx))
        }
    }

    /// Keep pinned tabs before unpinned tabs in every tab strip. Stable so
    /// relative order within each partition is preserved.
    pub(crate) fn normalize_pinned_order(&mut self) {
        if let Some(split) = self.split.as_mut() {
            let mut changed = false;
            for group in &mut split.groups {
                let mut pinned = Vec::new();
                let mut unpinned = Vec::new();
                for &tab in &group.tabs {
                    if self.docs.get(tab).is_some_and(|open| open.pinned) {
                        pinned.push(tab);
                    } else {
                        unpinned.push(tab);
                    }
                }
                if !pinned.is_empty() && !unpinned.is_empty() {
                    pinned.extend(unpinned);
                    if pinned != group.tabs {
                        group.tabs = pinned;
                        changed = true;
                    }
                }
            }
            if changed {
                split.sync_legacy();
            }
        } else {
            let mut order: Vec<usize> = (0..self.docs.len()).collect();
            order.sort_by_key(|&i| !self.docs[i].pinned);
            if order.iter().enumerate().any(|(pos, &old)| pos != old) {
                self.reorder_docs(&order);
            }
        }
    }

    /// Pin a tab at the end of the pinned region and make it permanent.
    pub fn pin_doc(&mut self, idx: usize) {
        let Some(open) = self.docs.get_mut(idx) else {
            return;
        };
        if open.pinned && !open.preview {
            return;
        }
        open.pinned = true;
        open.preview = false;
        self.normalize_pinned_order();
        self.schedule_session_save();
    }

    /// Unpin a tab; it stays a permanent tab.
    pub fn unpin_doc(&mut self, idx: usize) {
        let Some(open) = self.docs.get_mut(idx) else {
            return;
        };
        if !open.pinned {
            return;
        }
        open.pinned = false;
        self.normalize_pinned_order();
        self.schedule_session_save();
    }

    pub fn unpin_all_editors(&mut self) {
        if self.docs.iter().any(|open| open.pinned) {
            for open in &mut self.docs {
                open.pinned = false;
            }
            self.normalize_pinned_order();
            self.schedule_session_save();
        }
    }

    /// Turn the active preview tab (if any) into a permanent tab.
    pub fn keep_active_editor(&mut self) {
        let Some(idx) = self.active else {
            return;
        };
        if let Some(open) = self.docs.get_mut(idx) {
            if open.preview {
                open.preview = false;
                self.schedule_session_save();
            }
        }
    }

    pub fn pin_active_editor(&mut self) {
        if let Some(idx) = self.active {
            self.pin_doc(idx);
        }
    }

    pub fn unpin_active_editor(&mut self) {
        if let Some(idx) = self.active {
            self.unpin_doc(idx);
        }
    }

    /// Editing a preview tab turns it into a permanent tab (VS Code preview
    /// promotion). Hot path: one bool read, no allocation when already
    /// permanent.
    pub(super) fn promote_active_preview(&mut self) {
        if let Some(open) = self.active.and_then(|idx| self.docs.get_mut(idx)) {
            if open.preview {
                open.preview = false;
            }
        }
    }

    pub fn new_untitled(&mut self) {
        self.sync_navigation_location(navigation::NavReason::Normal);
        self.untitled_counter += 1;
        let doc = TextDocument::empty();
        let untitled = Some(format!("Untitled-{}", self.untitled_counter));
        self.docs.push(OpenDoc::fresh(doc, 0.0, 0.0, untitled));
        self.active = Some(self.docs.len() - 1);
        self.active_webview = None;
        self.settings_open = false;
        self.keybindings_open = false;
        self.keybinding_recording = None;
        self.diff_editor = None;
        self.merge_editor = None;
        self.note_split_active();
        self.focus = FocusArea::Editor;
        self.schedule_session_save();
    }

    pub fn doc_display_name(&self, idx: usize) -> String {
        match self.docs.get(idx) {
            Some(open) => open
                .untitled
                .clone()
                .filter(|_| open.doc.path.is_none())
                .unwrap_or_else(|| open.doc.name()),
            None => String::new(),
        }
    }

    /// Switch to the next (`delta > 0`) or previous editor tab, wrapping
    /// around. Does nothing with fewer than two open documents.
    pub fn cycle_editor(&mut self, delta: isize) {
        let tabs: Vec<usize> = match self.split.as_ref() {
            Some(split) => split
                .tabs(split.active_group)
                .iter()
                .copied()
                .filter(|&i| i < self.docs.len())
                .collect(),
            None => (0..self.docs.len()).collect(),
        };
        let n = tabs.len();
        if n < 2 {
            return;
        }
        let cur = self.active.unwrap_or(tabs[0]);
        let pos = tabs.iter().position(|&i| i == cur).unwrap_or(0);
        let next = tabs[((pos as isize + delta).rem_euclid(n as isize)) as usize];
        self.activate_doc(next);
    }

    pub(crate) fn note_split_active(&mut self) {
        let active = self.active;
        if let Some(split) = self.split.as_mut() {
            if split.groups.is_empty() {
                return;
            }
            let group = split.active_group.min(split.groups.len() - 1);
            split.active_group = group;
            split.set_active(group, active);
        }
    }

    /// Settings and webviews are rendered as global tabs outside the editor
    /// split grid. Collapse any active split first so the split state never
    /// remains hidden behind those views with stale group tabs and splitters.
    pub(super) fn collapse_split_for_global_view(&mut self) {
        self.tab_drag = None;
        if self.split.take().is_some() {
            if matches!(self.resize_drag, Some(ResizeDrag::EditorSplit { .. })) {
                self.resize_drag = None;
            }
            self.editor_tab_menu = None;
            self.editor_tab_menu_submenus.clear();
        }
    }

    pub(super) fn show_global_webview(&mut self, panel_id: &str) {
        self.collapse_split_for_global_view();
        self.settings_open = false;
        self.keybindings_open = false;
        self.keybinding_recording = None;
        self.diff_editor = None;
        self.merge_editor = None;
        self.active_webview = Some(panel_id.to_string());
        self.focus = FocusArea::Editor;
    }

    fn split_editor_group_with(&mut self, orientation: SplitOrientation) {
        let Some(idx) = self.active else {
            self.status_message = Some("Open a file before splitting the editor".into());
            return;
        };
        if self.split.is_none() {
            self.split = Some(EditorSplit::single(
                (0..self.docs.len()).collect(),
                Some(idx),
            ));
        }
        let Some(split) = self.split.as_mut() else {
            return;
        };
        let group = split.active_group.min(split.groups.len().saturating_sub(1));
        split.split_group(group, Some(idx), orientation);
        split.active_group = split.groups.len() - 1;
        split.sync_legacy();
        self.focus = FocusArea::Editor;
        self.find.index = 0;
        self.status_message = Some(match orientation {
            SplitOrientation::Horizontal => "Split editor right".into(),
            SplitOrientation::Vertical => "Split editor down".into(),
        });
        self.schedule_session_save();
    }

    pub(crate) fn split_editor_group(&mut self) {
        self.split_editor_group_with(SplitOrientation::Horizontal);
    }

    pub(crate) fn split_editor_group_down(&mut self) {
        self.split_editor_group_with(SplitOrientation::Vertical);
    }

    pub(crate) fn close_editor_group(&mut self) {
        let Some(mut split) = self.split.clone() else {
            self.status_message = Some("Only one editor group is open".into());
            return;
        };
        if split.groups.len() <= 1 {
            self.split = None;
            self.status_message = Some("Only one editor group is open".into());
            return;
        }
        let group = split.active_group.min(split.groups.len() - 1);
        split.remove_group_at(group);
        self.retain_groups_docs(&mut split);
        if split.groups.len() == 1 {
            let remaining = split.groups.remove(0);
            self.split = None;
            self.active = remaining
                .active
                .filter(|&i| i < self.docs.len())
                .or_else(|| remaining.tabs.first().copied())
                .filter(|&i| i < self.docs.len())
                .or_else(|| (!self.docs.is_empty()).then_some(0));
            if self.docs.is_empty() {
                self.find.open = false;
            }
        } else {
            split.sync_legacy();
            self.active = split
                .groups
                .get(split.active_group)
                .and_then(|g| g.active.or_else(|| g.tabs.first().copied()));
            self.split = Some(split);
        }
        self.focus = FocusArea::Editor;
        self.find.index = 0;
        self.tab_menu_reset();
        self.schedule_session_save();
        self.status_message = Some("Closed editor group".into());
    }

    /// Reorder `docs` to match `order` (a permutation of existing indices)
    /// and remap every index-based reference (`active`, split tabs/active).
    fn reorder_docs(&mut self, order: &[usize]) {
        if order.len() != self.docs.len() {
            return;
        }
        let mut seen = vec![false; order.len()];
        for &old in order {
            if old >= seen.len() || seen[old] {
                return;
            }
            seen[old] = true;
        }
        let mut slots: Vec<Option<OpenDoc>> = self.docs.drain(..).map(Some).collect();
        self.docs = order.iter().filter_map(|&old| slots[old].take()).collect();
        let mut remap = vec![0usize; order.len()];
        for (new_idx, &old_idx) in order.iter().enumerate() {
            remap[old_idx] = new_idx;
        }
        if let Some(active) = self.active {
            if let Some(&new) = remap.get(active) {
                self.active = Some(new);
            }
        }
        if let Some(split) = self.split.as_mut() {
            for group in &mut split.groups {
                for tab in &mut group.tabs {
                    if let Some(&new) = remap.get(*tab) {
                        *tab = new;
                    }
                }
                group.active = group.active.and_then(|a| remap.get(a).copied());
            }
            split.sync_legacy();
        }
        self.tab_menu_reset();
        self.context_menu = None;
    }

    /// Collapse a split that has been reduced to a single group back into the
    /// single-group tab mode, keeping that group's tab order as the document
    /// order.
    fn collapse_single_group_split(&mut self) {
        let Some(split) = self.split.as_ref() else {
            return;
        };
        if split.groups.len() != 1 {
            return;
        }
        let tabs = split.groups[0].tabs.clone();
        let mut order = Vec::with_capacity(self.docs.len());
        for tab in tabs {
            if tab < self.docs.len() && !order.contains(&tab) {
                order.push(tab);
            }
        }
        for i in 0..self.docs.len() {
            if !order.contains(&i) {
                order.push(i);
            }
        }
        self.reorder_docs(&order);
        let remaining = self
            .split
            .take()
            .and_then(|mut split| split.groups.pop());
        if let Some(group) = remaining {
            if let Some(active) = group.active {
                self.active = Some(active);
            }
        }
    }

    fn reorder_group_tabs(&mut self, group: usize, doc: usize, insert_index: usize) -> bool {
        let Some(split) = self.split.as_mut() else {
            return false;
        };
        let Some(g) = split.groups.get_mut(group) else {
            return false;
        };
        let Some(from) = g.tabs.iter().position(|&i| i == doc) else {
            return false;
        };
        g.tabs.remove(from);
        let target = insert_index.min(g.tabs.len());
        if target == from {
            g.tabs.insert(from, doc);
            return false;
        }
        g.tabs.insert(target, doc);
        split.sync_legacy();
        true
    }

    /// Move an open editor tab from one split group to another, optionally at
    /// a specific tab index in the target group. Empty source groups collapse
    /// like VS Code's move-editor commands.
    pub(crate) fn move_tab_to_group(
        &mut self,
        from_group: usize,
        doc: usize,
        to_group: usize,
        insert_index: Option<usize>,
    ) -> bool {
        if doc >= self.docs.len() {
            return false;
        }
        if self.split.is_none() {
            if from_group != 0 || to_group != 0 {
                return false;
            }
            let Some(index) = insert_index else {
                return false;
            };
            let order: Vec<usize> = (0..self.docs.len()).filter(|&i| i != doc).collect();
            let target = index.min(order.len());
            if target == doc {
                return false;
            }
            let mut order = order;
            order.insert(target, doc);
            self.reorder_docs(&order);
            self.normalize_pinned_order();
            self.find.index = 0;
            self.schedule_session_save();
            return true;
        }
        let Some(mut split) = self.split.take() else {
            return false;
        };
        if from_group >= split.groups.len() || to_group >= split.groups.len() {
            self.split = Some(split);
            return false;
        }
        if from_group == to_group {
            self.split = Some(split);
            let mut changed = false;
            if let Some(index) = insert_index {
                changed = self.reorder_group_tabs(to_group, doc, index);
            }
            if changed {
                self.normalize_pinned_order();
                self.find.index = 0;
                self.tab_menu_reset();
                self.schedule_session_save();
            }
            return changed;
        }
        let Some(pos) = split.groups[from_group]
            .tabs
            .iter()
            .position(|&i| i == doc)
        else {
            self.split = Some(split);
            return false;
        };
        split.groups[from_group].tabs.remove(pos);
        if split.groups[from_group].active == Some(doc) {
            let fallback = split.groups[from_group]
                .tabs
                .get(pos.min(split.groups[from_group].tabs.len().saturating_sub(1)))
                .copied();
            split.groups[from_group].active = fallback;
        }
        let target_tabs = &mut split.groups[to_group].tabs;
        if let Some(existing) = target_tabs.iter().position(|&i| i == doc) {
            target_tabs.remove(existing);
        }
        let insert = insert_index
            .unwrap_or(target_tabs.len())
            .min(target_tabs.len());
        target_tabs.insert(insert, doc);
        split.groups[to_group].active = Some(doc);

        let mut active_group = to_group;
        if split.groups[from_group].tabs.is_empty() {
            split.remove_group_at(from_group);
            if from_group < to_group {
                active_group = to_group - 1;
            }
        }
        split.active_group = active_group.min(split.groups.len().saturating_sub(1));
        let group = split.active_group;
        split.set_active(group, Some(doc));
        self.active = Some(doc);
        self.split = Some(split);
        self.normalize_pinned_order();
        if self.split.as_ref().is_some_and(|s| s.groups.len() <= 1) {
            self.collapse_single_group_split();
        }
        self.focus = FocusArea::Editor;
        self.find.index = 0;
        self.tab_menu_reset();
        self.schedule_session_save();
        true
    }

    pub(crate) fn begin_tab_drag(&mut self, group: usize, doc: usize, x: f32, y: f32) {
        self.tab_drag = Some(TabDrag {
            group,
            doc,
            start: (x, y),
            pointer: (x, y),
            active: false,
            drop_group: None,
            drop_index: None,
        });
    }

    fn update_tab_drag(
        &mut self,
        x: f32,
        y: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.tab_drag.as_ref() else {
            return;
        };
        let start = drag.start;
        let became_active = !drag.active
            && (x - start.0).powi(2) + (y - start.1).powi(2)
                >= TAB_DRAG_THRESHOLD * TAB_DRAG_THRESHOLD;
        let dragged_doc = drag.doc;
        if became_active {
            window.set_pointer_capture(cx);
            if let Some(drag) = self.tab_drag.as_mut() {
                drag.active = true;
            }
        } else if !drag.active {
            if let Some(drag) = self.tab_drag.as_mut() {
                drag.pointer = (x, y);
            }
            return;
        }
        let target = self.tab_drop_target(x, y, dragged_doc);
        if let Some(drag) = self.tab_drag.as_mut() {
            drag.pointer = (x, y);
            drag.drop_group = target.map(|(group, _)| group);
            drag.drop_index = target.map(|(_, index)| index);
        }
    }

    /// Snapshot tab bar/tab rectangles from the last rendered frame while a
    /// drag is active. Event listeners cannot query arbitrary element bounds
    /// because the frame is lent out during dispatch.
    pub(super) fn capture_tab_layout(&mut self, window: &Window) {
        self.tab_bar_rects.clear();
        self.tab_rects.clear();
        let split_mode = self.split.is_some();
        let group_count = self
            .split
            .as_ref()
            .map(|split| split.groups.len())
            .unwrap_or(1);
        for group in 0..group_count {
            let bar = window
                .bounds_of(&format!("tabs-bar-{group}"))
                .map(TabRect::from_bounds)
                .unwrap_or_default();
            self.tab_bar_rects.push(bar);
            if split_mode {
                let tabs = self
                    .split
                    .as_ref()
                    .map(|split| split.tabs(group).to_vec())
                    .unwrap_or_default();
                for doc in tabs {
                    if let Some(bounds) = window.bounds_of(&format!("tab-{group}-{doc}")) {
                        self.tab_rects
                            .push((group, doc, TabRect::from_bounds(bounds)));
                    }
                }
            } else {
                for doc in 0..self.docs.len() {
                    if let Some(bounds) = window.bounds_of(&format!("tab-{doc}")) {
                        self.tab_rects
                            .push((group, doc, TabRect::from_bounds(bounds)));
                    }
                }
            }
        }
    }

    fn finish_tab_drag(&mut self) {
        let Some(drag) = self.tab_drag.take() else {
            return;
        };
        if !drag.active {
            return;
        }
        if let (Some(group), Some(index)) = (drag.drop_group, drag.drop_index) {
            self.move_tab_to_group(drag.group, drag.doc, group, Some(index));
        }
    }

    /// Resolve the tab bar under the pointer and the insertion index within
    /// that group's tabs (counting only tabs other than the dragged one, so
    /// the index applies after the drag source is removed).
    fn tab_drop_target(&self, x: f32, y: f32, dragged_doc: usize) -> Option<(usize, usize)> {
        let mut best: Option<(usize, f32)> = None;
        for (group, bar) in self.tab_bar_rects.iter().enumerate() {
            if bar.w <= 0.0 || bar.h <= 0.0 {
                continue;
            }
            let left = bar.x;
            let top = bar.y;
            let right = left + bar.w;
            let bottom = top + bar.h;
            let dx = if x < left {
                left - x
            } else if x > right {
                x - right
            } else {
                0.0
            };
            let dy = if y < top {
                top - y
            } else if y > bottom {
                y - bottom
            } else {
                0.0
            };
            if dy > TAB_DROP_VERTICAL_SLOP {
                continue;
            }
            let score = dx * dx + dy * dy;
            match best {
                Some((_, best_score)) if best_score <= score => {}
                _ => best = Some((group, score)),
            }
        }
        let (group, _) = best?;
        let mut insert = 0usize;
        for &(rect_group, doc, rect) in &self.tab_rects {
            if rect_group == group && doc != dragged_doc && x > rect.center_x() {
                insert += 1;
            }
        }
        Some((group, insert))
    }

    /// Move the active editor into a newly created split group to the right.
    pub(crate) fn move_active_editor_to_new_group(&mut self) {
        let Some(doc) = self.active else {
            self.status_message = Some("Open a file before moving it".into());
            return;
        };
        if self.split.is_none() {
            self.split = Some(EditorSplit::single(
                (0..self.docs.len()).collect(),
                Some(doc),
            ));
        }
        let Some(split) = self.split.as_mut() else {
            return;
        };
        let source = split.active_group.min(split.groups.len().saturating_sub(1));
        // A sole editor stays visible in the source group so Split/Move into
        // New Group mirrors VS Code's split behavior instead of closing the
        // source and immediately collapsing back.
        let keep_in_source = split.groups[source].tabs.len() <= 1;
        split.split_group(source, Some(doc), SplitOrientation::Horizontal);
        let new_group = split.groups.len() - 1;
        if !keep_in_source {
            if let Some(pos) = split.groups[source].tabs.iter().position(|&i| i == doc) {
                split.groups[source].tabs.remove(pos);
                let fallback = split.groups[source]
                    .tabs
                    .get(pos.min(split.groups[source].tabs.len().saturating_sub(1)))
                    .copied();
                split.groups[source].active = fallback;
            }
        }
        split.active_group = new_group;
        split.sync_legacy();
        self.active = Some(doc);
        self.focus = FocusArea::Editor;
        self.find.index = 0;
        self.tab_menu_reset();
        self.schedule_session_save();
        self.status_message = Some("Moved editor to new group".into());
    }

    /// Move the active editor into the next (`delta > 0`) or previous
    /// (`delta < 0`) editor group, wrapping around groups. With one group,
    /// this creates a new group like VS Code's move-to-group commands.
    pub(crate) fn move_active_editor_to_adjacent_group(&mut self, delta: isize) {
        let Some(doc) = self.active else {
            self.status_message = Some("Open a file before moving it".into());
            return;
        };
        let Some(split) = self.split.as_ref() else {
            self.move_active_editor_to_new_group();
            return;
        };
        let len = split.groups.len();
        if len <= 1 {
            self.move_active_editor_to_new_group();
            return;
        }
        let from = split.active_group.min(len - 1);
        let to = (from as isize + delta).rem_euclid(len as isize) as usize;
        let moved = self.move_tab_to_group(from, doc, to, None);
        if moved {
            self.status_message = Some(if delta > 0 {
                "Moved editor to next group".into()
            } else {
                "Moved editor to previous group".into()
            });
        }
    }

    pub(crate) fn focus_editor_group(&mut self, mut group: usize) {
        self.sync_navigation_location(navigation::NavReason::Normal);
        let target = {
            let Some(split) = self.split.as_ref() else {
                return;
            };
            if group >= split.groups.len() || split.active_group == group {
                self.focus = FocusArea::Editor;
                return;
            }
            split.groups[group]
                .active
                .filter(|&i| i < self.docs.len())
                .or_else(|| {
                    split.groups[group]
                        .tabs
                        .first()
                        .copied()
                        .filter(|&i| i < self.docs.len())
                })
        };
        if let Some(idx) = target {
            if self
                .docs
                .get(idx)
                .is_some_and(|o| o.restore_token.is_some())
            {
                let sibling = self.split.as_ref().and_then(|split| {
                    split.groups.get(group).and_then(|g| {
                        g.tabs
                            .iter()
                            .copied()
                            .find(|&tab| tab != idx && tab < self.docs.len())
                    })
                });
                if !self.ensure_doc_hydrated(idx) {
                    // Dropping an unreadable placeholder can collapse groups
                    // and shift document indices. Find the requested group
                    // again through a surviving sibling tab rather than using
                    // the stale pre-hydration indices.
                    let Some(sibling) = sibling else {
                        return;
                    };
                    let sibling = if sibling > idx { sibling - 1 } else { sibling };
                    let Some(found) = self.split.as_ref().and_then(|split| {
                        (0..split.groups.len())
                            .find(|&g| split.groups[g].tabs.contains(&sibling))
                    }) else {
                        return;
                    };
                    group = found;
                }
            }
        }
        let Some(split) = self.split.as_mut() else {
            return;
        };
        if group >= split.groups.len() || split.active_group == group {
            self.focus = FocusArea::Editor;
            return;
        }
        let current = split.active_group.min(split.groups.len() - 1);
        split.set_active(current, self.active);
        split.active_group = group;
        let target = split.groups[group]
            .active
            .filter(|&i| i < self.docs.len())
            .or_else(|| {
                split.groups[group]
                    .tabs
                    .first()
                    .copied()
                    .filter(|&i| i < self.docs.len())
            });
        split.set_active(group, target);
        self.active = target;
        self.focus = FocusArea::Editor;
        self.find.index = 0;
    }

    /// Remove documents that are no longer referenced by any group in
    /// `split`, remapping the surviving group tabs and active indices.
    fn retain_groups_docs(&mut self, split: &mut EditorSplit) {
        let mut keep = vec![false; self.docs.len()];
        for group in &split.groups {
            for &tab in &group.tabs {
                if tab < keep.len() {
                    keep[tab] = true;
                }
            }
        }
        let mut removed = Vec::new();
        for i in (0..self.docs.len()).rev() {
            if keep[i] {
                continue;
            }
            self.record_closed_editor(i);
            if let Some(open) = self.docs.get(i) {
                if let Some(path) = open.doc.path.clone() {
                    let lang = open.doc.language;
                    self.lsp_did_close(&path, lang);
                }
            }
            self.forget_deferred_doc(i);
            self.docs.remove(i);
            removed.push(i);
        }
        if removed.is_empty() {
            split.sync_legacy();
            return;
        }
        removed.sort_unstable();
        let remap = |old: usize| old - removed.partition_point(|&r| r < old);
        for group in &mut split.groups {
            group.tabs.retain(|&i| i < keep.len() && keep[i]);
            for tab in &mut group.tabs {
                *tab = remap(*tab);
            }
            group.active = group
                .active
                .filter(|&i| i < keep.len() && keep[i])
                .map(remap)
                .filter(|&i| i < self.docs.len())
                .or_else(|| group.tabs.first().copied());
        }
        self.active = self
            .active
            .map(remap)
            .filter(|&i| i < self.docs.len())
            .or_else(|| {
                split
                    .groups
                    .get(split.active_group)
                    .and_then(|g| g.active.or_else(|| g.tabs.first().copied()))
            })
            .or_else(|| (!self.docs.is_empty()).then_some(0));
        if self.docs.is_empty() {
            self.find.open = false;
        }
        split.sync_legacy();
        self.tab_menu_reset();
        self.find.index = 0;
        self.schedule_session_save();
    }

    fn keep_only_docs_in_tabs(&mut self, keep_tabs: &[usize], keep_active: Option<usize>) {
        let mut keep: Vec<usize> = keep_tabs
            .iter()
            .copied()
            .filter(|&i| i < self.docs.len())
            .collect();
        keep.sort_unstable();
        keep.dedup();
        let mut removed = Vec::new();
        for i in (0..self.docs.len()).rev() {
            if keep.contains(&i) {
                continue;
            }
            self.record_closed_editor(i);
            if let Some(open) = self.docs.get(i) {
                if let Some(path) = open.doc.path.clone() {
                    let lang = open.doc.language;
                    self.lsp_did_close(&path, lang);
                }
            }
            self.forget_deferred_doc(i);
            self.docs.remove(i);
            removed.push(i);
        }
        let remap = |old: usize| old - removed.iter().filter(|&&r| r < old).count();
        self.active = keep_active
            .map(remap)
            .filter(|&i| i < self.docs.len())
            .or_else(|| (!self.docs.is_empty()).then_some(0));
        self.tab_menu_reset();
        self.find.index = 0;
        if self.docs.is_empty() {
            self.find.open = false;
        }
        self.schedule_session_save();
    }

    fn tab_menu_reset(&mut self) {
        self.editor_tab_menu = None;
        self.editor_tab_menu_submenus.clear();
        self.context_menu = None;
    }

    pub fn activate_doc(&mut self, idx: usize) {
        let _ = self.activate_doc_checked(idx);
    }

    fn activate_doc_checked(&mut self, idx: usize) -> bool {
        self.sync_navigation_location(navigation::NavReason::Normal);
        if idx < self.docs.len() && self.ensure_doc_hydrated(idx) {
            self.active = Some(idx);
            self.active_webview = None;
            self.settings_open = false;
            self.keybindings_open = false;
            self.keybinding_recording = None;
            self.diff_editor = None;
            self.merge_editor = None;
            self.note_split_active();
            self.focus = FocusArea::Editor;
            self.find.index = 0;
            self.schedule_session_save();
            true
        } else {
            false
        }
    }

    /// Push a snapshot of the document at `idx` onto the bounded reopen
    /// history. Deferred placeholders reopen from disk using the session's
    /// saved cursor state.
    fn record_closed_editor(&mut self, idx: usize) {
        let Some(open) = self.docs.get(idx) else {
            return;
        };
        let disposed_untitled = if open.doc.path.is_none() {
            open.untitled.clone()
        } else {
            None
        };
        let meta = open
            .restore_token
            .and_then(|token| self.deferred_docs.get(&token));
        let (anchor, cursor, scroll_x, scroll_y, folds) = match meta {
            Some(meta) => (
                meta.anchor,
                meta.cursor,
                meta.scroll_x,
                meta.scroll_y,
                meta.folds.clone(),
            ),
            None => (
                open.doc.selection.anchor,
                open.doc.selection.cursor,
                open.scroll_x,
                open.scroll_y,
                sorted_folds(&open.folds),
            ),
        };
        let snapshot = if open.restore_token.is_none() && open.doc.path.is_none() {
            Some(open.doc.text())
        } else {
            None
        };
        self.closed_editors.push(ClosedEditor {
            path: open.doc.path.clone(),
            untitled: open.untitled.clone(),
            language: open.doc.language,
            anchor,
            cursor,
            scroll_x,
            scroll_y,
            folds,
            snapshot,
        });
        if self.closed_editors.len() > MAX_CLOSED_EDITORS {
            let excess = self.closed_editors.len() - MAX_CLOSED_EDITORS;
            self.closed_editors.drain(..excess);
        }
        if let Some(name) = disposed_untitled {
            self.navigation.remove_untitled(&name);
        }
    }

    /// Drop history entries beneath a path that was deleted from disk.
    pub(super) fn forget_closed_editors_under(&mut self, path: &Path) {
        let key = extensions::canonical_path_key(path);
        self.closed_editors.retain(|closed| {
            closed.path.as_deref().is_none_or(|p| {
                let p = extensions::canonical_path_key(p);
                p != key && !p.starts_with(&key)
            })
        });
    }

    /// Rebase history entries after a file or folder rename.
    pub(super) fn rename_closed_editors_under(&mut self, old: &Path, new: &Path) {
        let old_key = extensions::canonical_path_key(old);
        for closed in &mut self.closed_editors {
            let Some(path) = closed.path.as_ref() else {
                continue;
            };
            let key = extensions::canonical_path_key(path);
            if key == old_key {
                closed.path = Some(new.to_path_buf());
            } else if let Ok(rel) = key.strip_prefix(&old_key) {
                closed.path = Some(new.join(rel));
            }
        }
    }

    /// Reopen the most recently closed editor, restoring cursor, selection,
    /// scroll position, and untitled text.
    pub fn reopen_closed_editor(&mut self) {
        let Some(closed) = self.closed_editors.pop() else {
            self.status_message = Some("No closed editors to reopen".into());
            return;
        };
        let open = if let Some(path) = closed.path.as_ref() {
            match TextDocument::open(path) {
                Ok(doc) => OpenDoc::restored(
                    doc,
                    closed.anchor,
                    closed.cursor,
                    closed.scroll_x,
                    closed.scroll_y,
                    closed.untitled,
                ),
                Err(e) => {
                    self.status_message = Some(format!("Cannot reopen {}: {e}", path.display()));
                    return;
                }
            }
        } else {
            let text = closed.snapshot.as_deref().unwrap_or("");
            let mut doc = TextDocument::from_text(None, text);
            doc.language = closed.language;
            doc.dirty = !text.is_empty();
            OpenDoc::restored(
                doc,
                closed.anchor,
                closed.cursor,
                closed.scroll_x,
                closed.scroll_y,
                closed.untitled,
            )
        };
        let mut open = open;
        open.folds = closed.folds.iter().copied().collect();
        let label = open
            .untitled
            .clone()
            .filter(|_| open.doc.path.is_none())
            .unwrap_or_else(|| open.doc.name());
        let path = open.doc.path.clone();
        self.sync_navigation_location(navigation::NavReason::Normal);
        let idx = self.docs.len();
        self.docs.push(open);
        self.active = Some(idx);
        self.active_webview = None;
        self.settings_open = false;
        self.keybindings_open = false;
        self.keybinding_recording = None;
        self.diff_editor = None;
        self.merge_editor = None;
        self.note_split_active();
        self.focus = FocusArea::Editor;
        self.find.index = 0;
        if let Some(path) = path {
            self.workspace.reveal(&path);
            self.lsp_did_open(idx);
        }
        self.status_message = Some(format!("Reopened {label}"));
        self.schedule_session_save();
    }

    fn close_tab_now(&mut self, idx: usize) {
        if idx >= self.docs.len() {
            return;
        }
        self.record_closed_editor(idx);
        if let Some(open) = self.docs.get(idx) {
            if let Some(path) = open.doc.path.clone() {
                let lang = open.doc.language;
                self.lsp_did_close(&path, lang);
            }
        }
        if self.split.is_some() {
            // Split groups index into `docs`; remove the document through the
            // split-aware path so every group is remapped and empty groups
            // collapse instead of retaining stale or shifted tab indices.
            self.remove_doc_everywhere(idx);
            return;
        }
        self.forget_deferred_doc(idx);
        self.clear_doc_backup(idx);
        self.docs.remove(idx);
        self.active = match self.active {
            None => None,
            Some(_) if self.docs.is_empty() => None,
            Some(a) => {
                if a > idx {
                    Some(a - 1)
                } else if a == idx {
                    Some(idx.min(self.docs.len() - 1))
                } else {
                    Some(a)
                }
            }
        };
        self.find.index = 0;
        if self.docs.is_empty() {
            self.find.open = false;
        }
        self.tab_menu_reset();
        self.schedule_session_save();
    }

    pub(crate) fn request_close_tab_in_group(&mut self, idx: usize, group: usize) {
        let Some(open) = self.docs.get(idx) else {
            return;
        };
        if open.doc.dirty {
            self.overlay = Overlay::Confirm(ConfirmState {
                message: format!(
                    "Do you want to save the changes you made to {}?",
                    self.doc_display_name(idx)
                ),
                action: ConfirmAction::CloseTab(idx, group),
            });
        } else {
            self.close_tab_in_group_now(idx, group);
        }
    }

    /// Close a tab in one editor group. The document stays open when another
    /// split group still shows it; closing the last tab in a split group
    /// collapses that group just like VS Code.
    pub(crate) fn close_tab_in_group_now(&mut self, idx: usize, group: usize) {
        if idx >= self.docs.len() {
            return;
        }
        if self.split.is_none() {
            self.close_tab_now(idx);
            return;
        }
        let Some(mut split) = self.split.clone() else {
            return;
        };
        let Some(target) = split.groups.get_mut(group) else {
            return;
        };
        let Some(pos) = target.tabs.iter().position(|&i| i == idx) else {
            return;
        };
        target.tabs.remove(pos);
        let fallback = if target.tabs.is_empty() {
            None
        } else {
            Some(target.tabs[pos.min(target.tabs.len() - 1)])
        };
        let group_active = target.active;
        let new_group_active = match group_active {
            Some(a) if a != idx && target.tabs.contains(&a) => Some(a),
            _ => fallback,
        };
        target.active = new_group_active;
        let group_empty = target.tabs.is_empty();
        let still_in_other = split
            .groups
            .iter()
            .enumerate()
            .any(|(gi, g)| gi != group && g.tabs.contains(&idx));

        if group_empty {
            split.remove_group_at(group);
            if split.groups.is_empty() {
                self.split = None;
                self.keep_only_docs_in_tabs(&[], None);
                self.focus = FocusArea::Editor;
                return;
            }
            if split.groups.len() == 1 {
                let remaining = split.groups.remove(0);
                self.split = None;
                self.keep_only_docs_in_tabs(&remaining.tabs, remaining.active);
                self.focus = FocusArea::Editor;
                self.status_message = Some("Closed editor group".into());
                return;
            }
            if still_in_other {
                split.sync_legacy();
                self.active = split
                    .groups
                    .get(split.active_group)
                    .and_then(|g| g.active.or_else(|| g.tabs.first().copied()));
                self.split = Some(split);
                self.focus = FocusArea::Editor;
                self.find.index = 0;
                self.tab_menu_reset();
                self.schedule_session_save();
                return;
            }
        } else if still_in_other {
            split.sync_legacy();
            if split.active_group == group {
                self.active = new_group_active;
            }
            self.split = Some(split);
            self.find.index = 0;
            self.tab_menu_reset();
            self.schedule_session_save();
            return;
        }

        // No group shows the document anymore: close the buffer and remap
        // every group's tab indices around the removed slot.
        self.record_closed_editor(idx);
        if let Some(open) = self.docs.get(idx) {
            if let Some(path) = open.doc.path.clone() {
                let lang = open.doc.language;
                self.lsp_did_close(&path, lang);
            }
        }
        self.forget_deferred_doc(idx);
        self.docs.remove(idx);
        for g in &mut split.groups {
            g.tabs.retain(|&i| i != idx);
            for tab in &mut g.tabs {
                if *tab > idx {
                    *tab -= 1;
                }
            }
            g.active = match g.active {
                Some(i) if i > idx => Some(i - 1),
                Some(i) if i == idx => g.tabs.first().copied(),
                other => other.filter(|&i| i < self.docs.len()),
            };
        }
        self.active = match self.active {
            Some(i) if i > idx => Some(i - 1),
            Some(i) if i == idx => split
                .groups
                .get(split.active_group)
                .and_then(|g| g.active.or_else(|| g.tabs.first().copied())),
            other => other.filter(|&i| i < self.docs.len()),
        };
        split.sync_legacy();
        self.split = Some(split);
        self.find.index = 0;
        if self.docs.is_empty() {
            self.find.open = false;
        }
        self.tab_menu_reset();
        self.schedule_session_save();
    }

    /// Tabs in the currently focused editor group.
    fn active_group_tabs(&self) -> Vec<usize> {
        match self.split.as_ref() {
            Some(split) => {
                let group = split.active_group.min(split.groups.len().saturating_sub(1));
                split
                    .groups
                    .get(group)
                    .map(|g| g.tabs.clone())
                    .unwrap_or_default()
            }
            None => (0..self.docs.len()).collect(),
        }
    }

    fn close_editors_now(&mut self, docs: &[usize], group: Option<usize>) {
        if let Some(group) = group {
            let mut targets = docs.to_vec();
            targets.sort_unstable_by(|a, b| b.cmp(a));
            for idx in targets {
                if self.split.is_none()
                    || self
                        .split
                        .as_ref()
                        .is_some_and(|split| group >= split.groups.len())
                {
                    break;
                }
                self.close_tab_in_group_now(idx, group);
            }
        } else {
            let mut targets = docs.to_vec();
            targets.sort_unstable_by(|a, b| b.cmp(a));
            for idx in targets {
                if idx < self.docs.len() {
                    self.close_tab_now(idx);
                }
            }
        }
    }

    fn request_close_editors(&mut self, docs: Vec<usize>, group: Option<usize>) {
        if docs.is_empty() {
            return;
        }
        let dirty = docs
            .iter()
            .filter(|&&idx| self.docs.get(idx).is_some_and(|open| open.doc.dirty))
            .count();
        if dirty == 0 {
            self.close_editors_now(&docs, group);
            return;
        }
        let message = if dirty == 1 {
            "Do you want to save the changes you made to 1 file?".to_string()
        } else {
            format!("Do you want to save the changes you made to {dirty} files?")
        };
        self.overlay = Overlay::Confirm(ConfirmState {
            message,
            action: ConfirmAction::CloseEditors { docs, group },
        });
    }

    pub(crate) fn request_close_others(&mut self) {
        let Some(active) = self.active else {
            return;
        };
        let group = self
            .split
            .as_ref()
            .map(|split| split.active_group.min(split.groups.len().saturating_sub(1)));
        let docs: Vec<usize> = self
            .active_group_tabs()
            .into_iter()
            .filter(|&idx| idx != active)
            .collect();
        self.request_close_editors(docs, group);
    }

    pub(crate) fn request_close_saved(&mut self) {
        let group = self
            .split
            .as_ref()
            .map(|split| split.active_group.min(split.groups.len().saturating_sub(1)));
        let docs: Vec<usize> = self
            .active_group_tabs()
            .into_iter()
            .filter(|&idx| {
                self.docs
                    .get(idx)
                    .is_some_and(|open| !open.doc.dirty)
            })
            .collect();
        self.close_editors_now(&docs, group);
    }

    pub(crate) fn request_close_to_right(&mut self) {
        let Some(active) = self.active else {
            return;
        };
        let tabs = self.active_group_tabs();
        let Some(pos) = tabs.iter().position(|&idx| idx == active) else {
            return;
        };
        let docs = tabs[pos + 1..].to_vec();
        if docs.is_empty() {
            return;
        }
        let group = self
            .split
            .as_ref()
            .map(|split| split.active_group.min(split.groups.len().saturating_sub(1)));
        self.request_close_editors(docs, group);
    }

    /// Save every dirty, on-disk document among `docs`. Untitled dirty
    /// buffers trigger Save As and return false so the close is postponed.
    pub(super) fn save_docs_for_close(&mut self, docs: &[usize]) -> bool {
        let mut failed = false;
        let mut untitled_dirty = None;
        for &idx in docs {
            let Some(open) = self.docs.get(idx) else {
                continue;
            };
            if !open.doc.dirty {
                continue;
            }
            if open.doc.path.is_none() {
                if untitled_dirty.is_none() {
                    untitled_dirty = Some(idx);
                }
                continue;
            }
            self.run_save_participants(idx, false);
            match self.docs[idx].doc.save() {
                Ok(()) => {
                    let name = self.docs[idx].doc.name().to_string();
                    self.clear_doc_backup(idx);
                    if let Some(path) = self.docs[idx].doc.path.clone() {
                        self.on_saved_path(&path);
                        self.lsp_did_save(&path);
                        self.exthost_did_save(&path);
                    }
                    self.status_message = Some(format!("Saved {name}"));
                    self.schedule_session_save();
                }
                Err(e) => {
                    self.status_message = Some(format!("Save failed: {e}"));
                    failed = true;
                }
            }
        }
        if let Some(idx) = untitled_dirty {
            self.active = Some(idx);
            self.save_as_prompt();
            return false;
        }
        !failed
    }

    /// File: Revert File. Prompts when the active buffer has unsaved edits,
    /// otherwise reloads immediately from disk.
    pub(crate) fn request_revert_file(&mut self) {
        let Some(idx) = self.active else {
            self.status_message = Some("No active editor to revert".into());
            return;
        };
        if self
            .docs
            .get(idx)
            .and_then(|open| open.doc.path.as_ref())
            .is_none()
        {
            self.status_message = Some("Cannot revert an untitled editor".into());
            return;
        }
        if self.docs.get(idx).is_some_and(|open| open.doc.dirty) {
            let name = self.docs[idx].doc.name();
            self.overlay = Overlay::Confirm(ConfirmState {
                message: format!("Do you want to revert the changes made to {name}?"),
                action: ConfirmAction::RevertFile(idx),
            });
        } else {
            self.revert_doc_to_disk(idx);
        }
    }

    /// Discard the buffer's in-memory contents and reload it from disk.
    pub(super) fn revert_doc_to_disk(&mut self, idx: usize) {
        if idx >= self.docs.len() || !self.ensure_doc_hydrated(idx) {
            return;
        }
        let Some(path) = self.docs[idx].doc.path.clone() else {
            self.status_message = Some("Cannot revert an untitled editor".into());
            return;
        };
        let lang = self.docs[idx].doc.language;
        match self.docs[idx].doc.revert_from_disk() {
            Ok(true) => {
                self.docs[idx].reset_caches_after_reload();
                self.clear_doc_backup(idx);
                self.lsp_did_close(&path, lang);
                self.lsp_did_open(idx);
                self.find.index = 0;
                let name = self.docs[idx].doc.name();
                self.status_message = Some(format!("Reverted {name}"));
                self.ensure_cursor_visible();
                self.schedule_session_save();
            }
            Ok(false) => {}
            Err(e) => {
                self.status_message = Some(format!("Revert failed: {e}"));
            }
        }
    }

    /// File: Close Folder. Prompts when buffers have unsaved edits, otherwise
    /// resets the workbench to the empty (no-folder) state.
    pub(crate) fn request_close_folder(&mut self, cx: &mut Context<Self>) {
        if self.workspace.root.is_none() {
            return;
        }
        let dirty = self.docs.iter().filter(|open| open.doc.dirty).count();
        if dirty > 0 {
            let message = if dirty == 1 {
                "Do you want to save the changes you made to 1 file?".to_string()
            } else {
                format!("Do you want to save the changes you made to {dirty} files?")
            };
            self.overlay = Overlay::Confirm(ConfirmState {
                message,
                action: ConfirmAction::CloseFolder,
            });
        } else {
            self.close_folder_now(cx);
        }
    }

    pub(crate) fn close_folder_now(&mut self, cx: &mut Context<Self>) {
        if self.workspace.root.is_none() {
            return;
        }
        // Flush the outgoing workspace's session before clearing the root so
        // its tabs and breakpoints stay associated with it.
        if self.session_dirty {
            self.save_session_now();
        }
        self.lsp_shutdown_all();
        self.workspace.close();
        self.ensure_watcher(cx);
        self.close_all_now_with_backups(true);
        // `close_all_now` schedules a save; suppress that until the empty
        // no-workspace state is written below.
        self.session_dirty = false;
        self.sidebar = SidebarView::Explorer;
        self.sidebar_visible = true;
        self.focus = FocusArea::Editor;
        self.find = FindState::default();
        self.git_root = None;
        self.git_status = GitStatus::default();
        self.git_branches.clear();
        self.scm_amend = false;
        self.scm_more_open = false;
        self.scm_message.clear();
        self.scm_collapsed_folders.clear();
        self.active_webview = None;
        self.settings_open = false;
        self.keybindings_open = false;
        self.keybinding_recording = None;
        self.diff_editor = None;
        self.merge_editor = None;
        self.reset_exthost_for_workspace();
        self.closed_editors.clear();
        self.navigation.clear();
        self.pending_save_all = false;
        self.reload_config();
        self.debug_stop(cx);
        self.restore_debug_breakpoints_from(None);
        self.refresh_launch_configs();
        self.status_message = Some("Closed folder".into());
        self.session_dirty = false;
        self.schedule_session_save();
    }

    pub(crate) fn request_close_all(&mut self) {
        let dirty = self.docs.iter().filter(|open| open.doc.dirty).count();
        if dirty > 0 {
            let message = if dirty == 1 {
                "Do you want to save the changes you made to 1 file?".to_string()
            } else {
                format!("Do you want to save the changes you made to {dirty} files?")
            };
            self.overlay = Overlay::Confirm(ConfirmState {
                message,
                action: ConfirmAction::CloseAll,
            });
        } else {
            self.close_all_now();
        }
    }

    pub(crate) fn close_all_now(&mut self) {
        self.close_all_now_with_backups(false);
    }

    /// Close all editors. Workspace switches preserve backups because the
    /// outgoing session still references them; an explicit close-all discards
    /// them like closing each tab.
    fn close_all_now_with_backups(&mut self, preserve_backups: bool) {
        if !preserve_backups {
            for idx in 0..self.docs.len() {
                self.clear_doc_backup(idx);
            }
        }
        for idx in 0..self.docs.len() {
            self.record_closed_editor(idx);
        }
        let open_docs: Vec<(PathBuf, Language)> = self
            .docs
            .iter()
            .filter_map(|o| o.doc.path.clone().map(|p| (p, o.doc.language)))
            .collect();
        for (path, lang) in open_docs {
            self.lsp_did_close(&path, lang);
        }
        self.docs.clear();
        self.deferred_docs.clear();
        self.active = None;
        self.split = None;
        self.editor_tab_menu = None;
        self.editor_tab_menu_submenus.clear();
        self.completion = None;
        self.hover = None;
        self.signature_help = None;
        self.signature_help_pending = false;
        self.references.clear();
        self.code_actions.clear();
        self.symbols.clear();
        self.close_hierarchy();
        self.rename_target = None;
        self.schedule_session_save();
    }

    fn request_close_tab(&mut self, idx: usize) {
        let group = self
            .split
            .as_ref()
            .map(|s| s.active_group)
            .unwrap_or(0);
        self.request_close_tab_in_group(idx, group);
    }

    /// Save every dirty buffer. Untitled buffers prompt Save As one at a time.
    fn save_all(&mut self) {
        self.pending_save_all = true;
        self.save_all_step();
    }

    fn save_all_step(&mut self) {
        let dirty: Vec<usize> = (0..self.docs.len())
            .filter(|&idx| self.docs.get(idx).is_some_and(|open| open.doc.dirty))
            .collect();
        let mut untitled = None;
        // Iterate in reverse so a failed hydration that removes a placeholder
        // cannot shift the indices still to visit.
        for idx in dirty.into_iter().rev() {
            let Some(open) = self.docs.get(idx) else {
                continue;
            };
            if !open.doc.dirty {
                continue;
            }
            if open.doc.path.is_none() {
                untitled = Some(idx);
                continue;
            }
            self.save_doc(idx);
        }
        if let Some(idx) = untitled {
            self.active = Some(idx);
            self.note_split_active();
            self.save_as_prompt();
        } else {
            self.pending_save_all = false;
        }
    }

    fn save_active(&mut self) {
        if self.diff_editor.is_some() {
            // Saving from a diff tab writes the right side to disk through the
            // diff editor's own save path.
            if let Some(editor) = self.diff_editor.as_mut() {
                if let Some(path) = editor.right_path.clone() {
                    match std::fs::write(&path, &editor.right_text) {
                        Ok(()) => {
                            editor.right_saved_text = editor.right_text.clone();
                            self.status_message = Some(format!("Saved {}", path.display()));
                        }
                        Err(err) => {
                            self.status_message = Some(format!("Save failed: {err}"));
                        }
                    }
                    return;
                }
            }
        }
        if self.merge_editor.is_some() {
            if let Some(editor) = self.merge_editor.as_mut() {
                let text = editor.merge.resolved_text();
                let path = editor.result_path.clone();
                match std::fs::write(&path, text) {
                    Ok(()) => {
                        self.status_message = Some(format!("Saved merge result to {}", path.display()));
                    }
                    Err(err) => {
                        self.status_message = Some(format!("Merge save failed: {err}"));
                    }
                }
                return;
            }
        }
        let Some(idx) = self.active else { return };
        if !self.ensure_doc_hydrated(idx) {
            return;
        }
        if self.docs[idx].doc.path.is_none() {
            let suggested = self
                .workspace
                .root
                .as_ref()
                .map(|r| r.join("untitled.txt").display().to_string())
                .unwrap_or_else(|| "untitled.txt".to_string());
            self.open_input(InputPurpose::SaveAs, "Save As", &suggested);
            return;
        }
        self.save_doc(idx);
    }

    fn save_doc(&mut self, idx: usize) {
        self.save_doc_with_reason(idx, false);
    }

    /// Run the save participants for `idx` before writing it. Explicit saves
    /// pass `auto_save = false`; auto-save passes `true` so the active editor's
    /// cursor lines stay protected, matching VS Code's
    /// save participants. Participants run before `formatOnSave`, matching
    /// upstream participant order, and formatting re-entry skips them because
    /// the initiating save already ran them.
    fn save_doc_with_reason(&mut self, idx: usize, auto_save: bool) {
        if idx >= self.docs.len() || !self.ensure_doc_hydrated(idx) {
            return;
        }
        let Some(path) = self.docs.get(idx).and_then(|o| o.doc.path.clone()) else {
            return;
        };
        if !self.formatting_before_save {
            self.run_save_participants(idx, auto_save);
        }
        let format_on_save =
            self.doc_bool_setting(idx, "editor.formatOnSave", self.settings.format_on_save);
        if format_on_save && !self.formatting_before_save {
            let lang = self.docs[idx].doc.language;
            if self.lsp_can_format(lang) || self.exthost_ready {
                self.formatting_before_save = true;
                self.lsp_request_formatting_for(idx, path, true);
                self.formatting_before_save = false;
                return;
            }
        }
        match self.docs[idx].doc.save() {
            Ok(()) => {
                self.status_message = Some(format!("Saved {}", self.docs[idx].doc.name()));
                self.clear_doc_backup(idx);
                if let Some(saved) = self.docs[idx].doc.path.clone() {
                    self.on_saved_path(&saved);
                    self.lsp_did_save(&saved);
                    self.exthost_did_save(&saved);
                }
                self.schedule_session_save();
            }
            Err(e) => {
                self.status_message = Some(format!("Save failed: {e}"));
            }
        }
    }

    /// Apply the file save participants to `idx`, matching VS Code's save
    /// participant order: `files.trimTrailingWhitespace`, then
    /// `files.trimFinalNewlines`, then `files.insertFinalNewline`.
    /// Auto-save protects the active editor's cursors from whitespace trimming;
    /// explicit saves trim every line. Cache refresh and document sync happen
    /// before the caller writes so language servers see the final content ahead
    /// of `didSave`.
    fn run_save_participants(&mut self, idx: usize, auto_save: bool) -> bool {
        if idx >= self.docs.len() {
            return false;
        }
        let mut changed = false;
        let trim_trailing = self.doc_bool_setting(
            idx,
            "files.trimTrailingWhitespace",
            self.settings.trim_trailing_whitespace,
        );
        if trim_trailing {
            let trim_in_strings = self.doc_bool_setting(
                idx,
                "files.trimTrailingWhitespaceInRegexAndStrings",
                self.settings.trim_trailing_whitespace_in_regex_and_strings,
            );
            let protected: Vec<Position> = if auto_save && self.active == Some(idx) {
                let open = &self.docs[idx];
                let mut cursors = vec![open.doc.cursor()];
                cursors.extend_from_slice(&open.extra_cursors);
                for selection in &open.extra_selections {
                    cursors.push(selection.anchor);
                    cursors.push(selection.cursor);
                }
                cursors
            } else {
                Vec::new()
            };
            changed |= self.docs[idx]
                .doc
                .trim_trailing_whitespace(&protected, trim_in_strings);
        }
        if self.doc_bool_setting(
            idx,
            "files.trimFinalNewlines",
            self.settings.trim_final_newlines,
        ) {
            changed |= self.docs[idx].doc.trim_final_newlines();
        }
        if self.doc_bool_setting(
            idx,
            "files.insertFinalNewline",
            self.settings.insert_final_newline,
        ) {
            changed |= self.docs[idx].doc.insert_final_newline();
        }
        if changed {
            self.docs[idx].refresh_max_line_cols();
            self.lsp_sync_changes();
            self.sync_exthost_documents();
        }
        changed
    }

    // ---- Explorer selection -------------------------------------------------

    /// Select a single Explorer entry and move the range anchor to it.
    pub(crate) fn select_explorer_single(&mut self, path: &Path) {
        self.workspace.selected = Some(path.to_path_buf());
        self.explorer_selection = vec![path.to_path_buf()];
        self.explorer_selection_anchor = Some(path.to_path_buf());
    }

    /// Whether `path` is part of the effective Explorer selection. A direct
    /// write to `workspace.selected` wins over a stale extended selection.
    pub fn explorer_is_selected(&self, path: &Path) -> bool {
        let Some(primary) = self.workspace.selected.as_deref() else {
            return self.explorer_selection.iter().any(|p| p == path);
        };
        if self.explorer_selection.iter().any(|p| p == primary) {
            self.explorer_selection.iter().any(|p| p == path)
        } else {
            primary == path
        }
    }

    /// Effective Explorer selection in visible tree-row order. Falls back to
    /// the single `workspace.selected` entry when no extended selection exists
    /// or when code selected a row directly.
    pub fn explorer_selected_paths(&self) -> Vec<PathBuf> {
        let source: Vec<PathBuf> = match self.workspace.selected.as_deref() {
            Some(primary) if self.explorer_selection.iter().any(|p| p == primary) => {
                self.explorer_selection.clone()
            }
            Some(primary) => vec![primary.to_path_buf()],
            None => self.explorer_selection.clone(),
        };
        if source.is_empty() {
            return source;
        }
        let rows = self.workspace.rows_shared();
        let mut ordered = Vec::with_capacity(source.len());
        for row in rows.iter() {
            if source.iter().any(|path| path == &row.path) && !ordered.contains(&row.path) {
                ordered.push(row.path.clone());
            }
        }
        for path in source {
            if !ordered.contains(&path) && path.exists() {
                ordered.push(path);
            }
        }
        ordered
    }

    fn extend_explorer_selection(&mut self, path: &Path) {
        let rows = self.workspace.rows_shared();
        let Some(to_idx) = rows.iter().position(|row| row.path == path) else {
            self.select_explorer_single(path);
            return;
        };
        let anchor = self
            .explorer_selection_anchor
            .clone()
            .or_else(|| self.workspace.selected.clone())
            .unwrap_or_else(|| path.to_path_buf());
        let from_idx = rows
            .iter()
            .position(|row| row.path == anchor)
            .unwrap_or(to_idx);
        let (start, end) = if from_idx <= to_idx {
            (from_idx, to_idx)
        } else {
            (to_idx, from_idx)
        };
        self.explorer_selection = rows[start..=end]
            .iter()
            .map(|row| row.path.clone())
            .collect();
        self.workspace.selected = Some(path.to_path_buf());
        self.explorer_selection_anchor = Some(anchor);
    }

    /// Apply the selection part of a left click on an Explorer tree row:
    /// plain selects, Ctrl toggles membership, Shift selects the range from
    /// the anchor. Opening/toggling happens on release (see
    /// `activate_explorer_row`) so press+drag does not mutate the tree layout.
    pub(crate) fn select_explorer_row(&mut self, path: &Path, mods: Modifiers) {
        self.focus = FocusArea::Explorer;
        self.focused_view = None;
        if mods.shift {
            self.extend_explorer_selection(path);
            return;
        }
        if mods.control {
            let was_selected = self.explorer_is_selected(path);
            let mut selection = self.explorer_selected_paths();
            if was_selected {
                selection.retain(|selected| selected != path);
                self.explorer_selection = selection;
                if self.workspace.selected.as_deref() == Some(path) {
                    self.workspace.selected = self.explorer_selection.last().cloned();
                }
            } else {
                if !selection.iter().any(|selected| selected == path) {
                    selection.push(path.to_path_buf());
                }
                self.explorer_selection = selection;
                self.workspace.selected = Some(path.to_path_buf());
            }
            self.explorer_selection_anchor = Some(path.to_path_buf());
            return;
        }
        // Pressing an already-selected row inside a multi-selection keeps the
        // selection so the press can start a drag of every selected entry;
        // the click-release path collapses it back to a single selection when
        // no drag happened.
        if self.explorer_is_selected(path) && self.explorer_selected_paths().len() > 1 {
            return;
        }
        self.select_explorer_single(path);
    }

    /// Open a file or toggle a folder on a plain Explorer click release.
    pub(crate) fn activate_explorer_row(&mut self, path: &Path, is_dir: bool) {
        self.focus = FocusArea::Explorer;
        self.focused_view = None;
        self.select_explorer_single(path);
        if is_dir {
            self.workspace.toggle_dir(path);
            self.prune_explorer_selection_to_visible();
        } else {
            self.load_file_preview(path);
        }
    }

    /// Double-clicking an Explorer file opens/promotes it as a permanent tab.
    pub(crate) fn activate_explorer_row_permanent(&mut self, path: &Path, is_dir: bool) {
        self.focus = FocusArea::Explorer;
        self.focused_view = None;
        self.select_explorer_single(path);
        if is_dir {
            self.workspace.toggle_dir(path);
            self.prune_explorer_selection_to_visible();
        } else {
            self.load_file(path);
        }
    }

    /// Open the Explorer context menu for `path`. Right-clicking a row that is
    /// already selected preserves the multi-selection; otherwise the row
    /// becomes the single selection.
    pub(crate) fn open_explorer_context(
        &mut self,
        path: PathBuf,
        is_dir: bool,
        x: f32,
        y: f32,
    ) {
        self.focus = FocusArea::Explorer;
        self.focused_view = None;
        let extended_primary = match self.workspace.selected.as_deref() {
            Some(primary) => self.explorer_selection.iter().any(|p| p == primary),
            None => !self.explorer_selection.is_empty(),
        };
        if extended_primary
            && self.explorer_selection.iter().any(|p| p == &path)
            && self.explorer_is_selected(&path)
        {
            self.workspace.selected = Some(path.clone());
            if self.explorer_selection_anchor.is_none() {
                self.explorer_selection_anchor = Some(path.clone());
            }
        } else {
            self.select_explorer_single(&path);
        }
        self.context_menu = Some(ContextMenuState {
            x,
            y,
            target: ContextMenuTarget::Explorer { path, is_dir },
            submenus: Vec::new(),
        });
    }

    /// Drop selected paths that are hidden by collapsed folders or no longer
    /// exist.
    pub(crate) fn prune_explorer_selection_to_visible(&mut self) {
        if self.explorer_selection.is_empty() {
            return;
        }
        let rows = self.workspace.rows_shared();
        let root = self.workspace.root.clone();
        let visible = |path: &PathBuf| {
            path.exists()
                && (Some(path.as_path()) == root.as_deref()
                    || rows.iter().any(|row| &row.path == path))
        };
        self.explorer_selection.retain(visible);
        if self.explorer_selection.is_empty() {
            self.explorer_selection_anchor = None;
        } else if self
            .explorer_selection_anchor
            .as_ref()
            .is_some_and(|anchor| !self.explorer_selection.contains(anchor))
        {
            self.explorer_selection_anchor = self.explorer_selection.first().cloned();
        }
    }

    /// Rebase Explorer selection paths beneath a moved/renamed entry.
    fn rebase_explorer_selection(&mut self, old: &Path, new: &Path) {
        let rebase = |path: &PathBuf| {
            if path == old {
                new.to_path_buf()
            } else if let Ok(rel) = path.strip_prefix(old) {
                new.join(rel)
            } else {
                path.clone()
            }
        };
        if !self.explorer_selection.is_empty() {
            let next: Vec<PathBuf> = self.explorer_selection.iter().map(rebase).collect();
            self.explorer_selection = next;
        }
        if let Some(anchor) = self.explorer_selection_anchor.as_mut() {
            *anchor = rebase(anchor);
        }
    }

    fn explorer_new_parent(&self) -> Option<PathBuf> {
        let root = self.workspace.root.clone()?;
        if let Some(selected) = self.workspace.selected.as_deref() {
            if selected.is_dir() {
                return Some(selected.to_path_buf());
            }
            if let Some(parent) = selected.parent() {
                if parent.starts_with(&root) {
                    return Some(parent.to_path_buf());
                }
            }
        }
        Some(root)
    }

    fn prompt_explorer_new(&mut self, is_dir: bool) {
        let Some(parent) = self.explorer_new_parent() else {
            self.status_message = Some("Open a folder first".into());
            return;
        };
        let (purpose, title) = if is_dir {
            (
                InputPurpose::NewFolder,
                "New Folder",
            )
        } else {
            (InputPurpose::NewFile, "New File")
        };
        self.explorer_prompt = Some(if is_dir {
            ExplorerPrompt::NewFolder { parent }
        } else {
            ExplorerPrompt::NewFile { parent }
        });
        self.open_input(purpose, title, "");
    }

    fn prompt_explorer_rename(&mut self) {
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Open a folder first".into());
            return;
        };
        let Some(path) = self
            .workspace
            .selected
            .clone()
            .filter(|path| path != &root && path.exists())
        else {
            self.status_message = Some("Select a file or folder to rename".into());
            return;
        };
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.is_empty() {
            self.status_message = Some("Cannot rename this entry".into());
            return;
        }
        self.explorer_prompt = Some(ExplorerPrompt::Rename { path });
        self.open_input(InputPurpose::RenameExplorerEntry, "Rename", &name);
    }

    fn prompt_active_file(&mut self, purpose: InputPurpose) {
        let title = match purpose {
            InputPurpose::DuplicateActiveFile => "Duplicate...",
            InputPurpose::RenameActiveFile => "Rename...",
            _ => return,
        };
        let Some(path) = self
            .active_doc()
            .and_then(|open| open.doc.path.clone())
        else {
            self.status_message = Some("The active editor must contain a file resource.".into());
            return;
        };
        let source = path.canonicalize().unwrap_or(path);
        if !source.is_file() {
            self.status_message = Some("The active editor must contain a file resource.".into());
            return;
        }
        let root = self.workspace.root.clone();
        let (base, relative) = match root.as_ref() {
            Some(root) if source.starts_with(root) => {
                let rel = source
                    .strip_prefix(root)
                    .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                if rel.is_empty() {
                    (root.clone(), source.to_string_lossy().into_owned())
                } else {
                    (root.clone(), rel)
                }
            }
            _ => {
                let Some(parent) = source.parent().map(Path::to_path_buf) else {
                    self.status_message = Some("Cannot determine the parent folder.".into());
                    return;
                };
                let name = source
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (parent, name)
            }
        };
        self.active_file_prompt = Some(ActiveFilePrompt {
            source,
            base,
            relative: relative.clone(),
        });
        self.open_input(purpose, title, &relative);
        if let Overlay::Input(state) = &mut self.overlay {
            state.placeholder = "Enter the new file path".to_string();
        }
    }

    fn submit_active_file(&mut self, purpose: InputPurpose, raw: &str, cx: &mut Context<Self>) {
        let Some(prompt) = self.active_file_prompt.clone() else {
            return;
        };
        let (title, is_duplicate) = match purpose {
            InputPurpose::DuplicateActiveFile => ("Duplicate...", true),
            InputPurpose::RenameActiveFile => ("Rename...", false),
            _ => return,
        };
        let placeholder = "Enter the new file path";
        let value = raw.trim();
        let parts = match parse_relative_entry_path(value) {
            Ok(parts) => parts,
            Err(message) => {
                self.reopen_input_with_validation(purpose, title, value, placeholder, message);
                return;
            }
        };
        let normalized = parts.join("/");
        if normalized == prompt.relative {
            if is_duplicate {
                self.reopen_input_with_validation(
                    purpose,
                    title,
                    value,
                    placeholder,
                    "The duplicate path must be different from the original.",
                );
            } else {
                self.active_file_prompt = None;
            }
            return;
        }
        let destination = parts
            .iter()
            .fold(prompt.base.clone(), |path, part| path.join(part));
        if !is_duplicate {
            if std::fs::symlink_metadata(&destination).is_ok() {
                self.reopen_input_with_validation(
                    purpose,
                    title,
                    value,
                    placeholder,
                    "A file or folder with this path already exists.",
                );
                return;
            }
            self.active_file_prompt = None;
            self.rename_active_file(&prompt.source, &destination, cx);
            return;
        }
        if std::fs::symlink_metadata(&destination).is_ok() {
            let target_name = destination
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| normalized.clone());
            self.overlay = Overlay::Confirm(ConfirmState {
                message: format!(
                    "A file with the name '{target_name}' already exists. Do you want to replace it?"
                ),
                action: ConfirmAction::DuplicateActiveFile {
                    source: prompt.source,
                    destination,
                },
            });
            return;
        }
        self.active_file_prompt = None;
        self.duplicate_active_file(&prompt.source, &destination, false, cx);
    }

    fn ensure_active_file_parent(
        destination: &Path,
    ) -> std::io::Result<Option<PathBuf>> {
        let Some(parent) = destination.parent() else {
            return Ok(None);
        };
        if parent.exists() {
            return Ok(None);
        }
        let mut top = parent.to_path_buf();
        while let Some(up) = top.parent() {
            if up.exists() {
                break;
            }
            top = up.to_path_buf();
        }
        std::fs::create_dir_all(parent)?;
        Ok(Some(top))
    }

    fn cleanup_created_parent(created: Option<PathBuf>) {
        if let Some(dir) = created {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn duplicate_active_file(
        &mut self,
        source: &Path,
        destination: &Path,
        overwrite: bool,
        cx: &mut Context<Self>,
    ) {
        let source_name = source
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| source.display().to_string());
        let display = self.rel_path(destination);
        let created = match Self::ensure_active_file_parent(destination) {
            Ok(created) => created,
            Err(err) => {
                self.status_message = Some(format!("Cannot duplicate {source_name}: {err}"));
                return;
            }
        };
        let in_workspace = self.workspace.root.as_ref().is_some_and(|root| {
            source.starts_with(root) && destination.starts_with(root)
        });
        let result = if in_workspace {
            self.workspace
                .copy_entry_with_overwrite(source, destination, overwrite)
        } else {
            copy_path_with_overwrite(source, destination, overwrite)
        };
        match result {
            Ok(path) => {
                if overwrite {
                    let dest_key = extensions::canonical_path_key(&path);
                    if let Some(idx) = self.docs.iter().position(|open| {
                        open.doc
                            .path
                            .as_ref()
                            .is_some_and(|p| extensions::canonical_path_key(p) == dest_key)
                    }) {
                        if !self.docs[idx].doc.dirty {
                            self.revert_doc_to_disk(idx);
                        }
                    }
                }
                self.workspace.reload();
                if let Some(parent) = path.parent() {
                    if parent.exists() {
                        self.workspace.expand(parent);
                    }
                }
                self.workspace.reveal(&path);
                self.select_explorer_single(&path);
                self.load_file(&path);
                self.status_message = Some(format!("Duplicated {source_name} to {display}"));
                self.focus = FocusArea::Editor;
                self.schedule_session_save();
                self.refresh_git(cx);
            }
            Err(err) => {
                Self::cleanup_created_parent(created);
                self.status_message = Some(format!("Cannot duplicate {source_name}: {err}"));
                self.focus = FocusArea::Editor;
            }
        }
    }

    fn duplicate_active_file_confirmed(
        &mut self,
        source: &Path,
        destination: &Path,
        cx: &mut Context<Self>,
    ) {
        self.active_file_prompt = None;
        self.duplicate_active_file(source, destination, true, cx);
    }

    fn duplicate_active_file_after_confirm_cancel(
        &mut self,
        _source: &Path,
        destination: &Path,
        _cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self.active_file_prompt.clone() else {
            return;
        };
        let relative = destination
            .strip_prefix(&prompt.base)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|_| destination.to_string_lossy().replace('\\', "/"));
        self.reopen_input_with_validation(
            InputPurpose::DuplicateActiveFile,
            "Duplicate...",
            &relative,
            "Enter the new file path",
            "",
        );
    }

    fn rename_active_file(&mut self, source: &Path, destination: &Path, cx: &mut Context<Self>) {
        let old_display = self.rel_path(source);
        let new_display = self.rel_path(destination);
        let created = match Self::ensure_active_file_parent(destination) {
            Ok(created) => created,
            Err(err) => {
                self.status_message = Some(format!("Cannot rename {old_display}: {err}"));
                self.focus = FocusArea::Editor;
                return;
            }
        };
        let in_workspace = self.workspace.root.as_ref().is_some_and(|root| {
            source.starts_with(root) && destination.starts_with(root)
        });
        let result = if in_workspace {
            self.workspace.move_entry(source, destination)
        } else {
            move_path(source, destination)
        };
        match result {
            Ok(new_path) => {
                if new_path != source {
                    self.apply_explorer_move(source, &new_path);
                }
                self.workspace.reload();
                if let Some(parent) = new_path.parent() {
                    if parent.exists() {
                        self.workspace.expand(parent);
                    }
                }
                self.workspace.reveal(&new_path);
                self.select_explorer_single(&new_path);
                self.status_message =
                    Some(format!("Renamed {old_display} to {new_display}"));
                self.focus = FocusArea::Editor;
                self.schedule_session_save();
                self.refresh_git(cx);
            }
            Err(err) => {
                Self::cleanup_created_parent(created);
                self.status_message = Some(format!("Cannot rename {old_display}: {err}"));
                self.focus = FocusArea::Editor;
            }
        }
    }

    fn explorer_delete_targets(&self) -> Vec<PathBuf> {
        let root = self.workspace.root.as_deref();
        let selected: Vec<PathBuf> = self
            .explorer_selected_paths()
            .into_iter()
            .filter(|path| Some(path.as_path()) != root && path.exists())
            .collect();
        // A selected folder already covers selected descendants; filter in
        // both orders so the confirmation count matches the actual operations.
        let mut targets: Vec<PathBuf> = Vec::with_capacity(selected.len());
        for path in selected {
            if targets
                .iter()
                .any(|kept| kept != &path && path.starts_with(kept))
            {
                continue;
            }
            targets.retain(|kept| kept == &path || !kept.starts_with(&path));
            if !targets.contains(&path) {
                targets.push(path);
            }
        }
        targets
    }

    fn prompt_explorer_delete(&mut self) {
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Open a folder first".into());
            return;
        };
        let selected = self.explorer_selected_paths();
        if !selected.is_empty() && selected.iter().all(|path| path == &root) {
            self.status_message = Some("Cannot delete the workspace root".into());
            return;
        }
        let targets = self.explorer_delete_targets();
        if targets.is_empty() {
            self.status_message = Some("Select a file or folder to delete".into());
            return;
        }
        if targets.len() == 1 {
            let path = targets.into_iter().next().unwrap();
            let is_dir = path.is_dir();
            self.request_explorer_delete(path, is_dir);
            return;
        }
        let mut has_dir = false;
        let mut has_file = false;
        for path in &targets {
            if path.is_dir() {
                has_dir = true;
            } else {
                has_file = true;
            }
        }
        let message = if has_dir && has_file {
            format!(
                "Are you sure you want to permanently delete the following {} files/directories and their contents?",
                targets.len()
            )
        } else if has_dir {
            format!(
                "Are you sure you want to permanently delete the following {} directories and their contents?",
                targets.len()
            )
        } else {
            format!(
                "Are you sure you want to permanently delete the following {} files?",
                targets.len()
            )
        };
        self.overlay = Overlay::Confirm(ConfirmState {
            message,
            action: ConfirmAction::DeletePaths { paths: targets },
        });
    }

    pub(super) fn request_explorer_delete(&mut self, path: PathBuf, is_dir: bool) {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let message = if is_dir {
            format!(
                "Are you sure you want to delete '{name}' and its contents? This action is irreversible."
            )
        } else {
            format!(
                "Are you sure you want to delete '{name}'? This action is irreversible."
            )
        };
        self.overlay = Overlay::Confirm(ConfirmState {
            message,
            action: ConfirmAction::DeletePath { path, is_dir },
        });
    }

    fn submit_explorer_new(&mut self, is_dir: bool, value: &str) {
        let Some(prompt) = self.explorer_prompt.take() else {
            return;
        };
        let parent = match prompt {
            ExplorerPrompt::NewFile { parent } | ExplorerPrompt::NewFolder { parent } => parent,
            ExplorerPrompt::Rename { .. } => return,
        };
        let result = if is_dir {
            self.workspace.create_dir(&parent, value)
        } else {
            self.workspace.create_file(&parent, value)
        };
        match result {
            Ok(path) => {
                self.workspace.reload();
                self.workspace.reveal(&path);
                if is_dir {
                    self.workspace.expand(&path);
                    self.select_explorer_single(&path);
                    self.focus = FocusArea::Explorer;
                    self.status_message =
                        Some(format!("Created folder {}", self.rel_path(&path)));
                } else {
                    let rel = self.rel_path(&path);
                    self.select_explorer_single(&path);
                    self.load_file(&path);
                    self.status_message = Some(format!("Created {rel}"));
                }
                self.schedule_session_save();
            }
            Err(e) => {
                self.status_message = Some(format!(
                    "Cannot create {}: {e}",
                    if is_dir { "folder" } else { "file" }
                ));
                self.focus = FocusArea::Explorer;
            }
        }
    }

    fn submit_explorer_rename(&mut self, value: &str, cx: &mut Context<Self>) {
        let Some(ExplorerPrompt::Rename { path }) = self.explorer_prompt.take() else {
            return;
        };
        let old_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        match self.workspace.rename_entry(&path, value) {
            Ok(new_path) => {
                if new_path != path {
                    self.rename_open_docs_under_path(&path, &new_path);
                    self.rename_closed_editors_under(&path, &new_path);
                    for meta in self.deferred_docs.values_mut() {
                        if meta.path == path {
                            meta.path = new_path.clone();
                        } else if let Ok(rel) = meta.path.strip_prefix(&path) {
                            meta.path = new_path.join(rel);
                        }
                    }
                    self.rebase_explorer_selection(&path, &new_path);
                    self.select_explorer_single(&new_path);
                    self.workspace.reload();
                    self.workspace.reveal(&new_path);
                    self.status_message =
                        Some(format!("Renamed {old_name} to {}", self.rel_path(&new_path)));
                    self.schedule_session_save();
                    self.refresh_git(cx);
                }
                self.focus = FocusArea::Explorer;
            }
            Err(e) => {
                self.status_message = Some(format!("Cannot rename {old_name}: {e}"));
                self.focus = FocusArea::Explorer;
            }
        }
    }

    fn delete_explorer_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let mut deleted: Vec<PathBuf> = Vec::new();
        let mut deleted_dirs = 0usize;
        let mut deleted_files = 0usize;
        let mut error: Option<String> = None;
        for path in paths {
            let display = self.rel_path(path);
            let is_dir = std::fs::symlink_metadata(path)
                .map(|meta| meta.file_type().is_dir())
                .unwrap_or_else(|_| path.is_dir());
            match self.workspace.delete_entry(path) {
                Ok(()) => {
                    self.close_open_docs_under_path(path);
                    self.forget_closed_editors_under(path);
                    deleted.push(path.clone());
                    if is_dir {
                        deleted_dirs += 1;
                    } else {
                        deleted_files += 1;
                    }
                }
                Err(err) => {
                    if error.is_none() {
                        error = Some(format!("Cannot delete {display}: {err}"));
                    }
                }
            }
        }
        if deleted.is_empty() {
            if let Some(error) = error {
                self.status_message = Some(error);
                self.focus = FocusArea::Explorer;
            }
            return;
        }
        let was_deleted = |path: &PathBuf| {
            deleted
                .iter()
                .any(|target| path == target || path.starts_with(target))
        };
        self.explorer_selection.retain(|path| !was_deleted(path));
        if self
            .explorer_selection_anchor
            .as_ref()
            .is_some_and(was_deleted)
        {
            self.explorer_selection_anchor = self.explorer_selection.first().cloned();
        }
        if let Some(clipboard) = self.explorer_clipboard.as_mut() {
            clipboard.paths.retain(|path| !was_deleted(path));
            if clipboard.paths.is_empty() {
                self.explorer_clipboard = None;
            }
        }
        let parent = deleted
            .first()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf);
        if self.workspace.selected.as_ref().is_some_and(was_deleted) {
            self.workspace.selected = parent.clone();
        }
        self.workspace.reload();
        if let Some(parent) = &parent {
            if parent.exists() {
                self.workspace.expand(parent);
            }
        }
        self.prune_explorer_selection_to_visible();
        self.status_message = Some(if let Some(error) = error {
            format!("Deleted {} items; {error}", deleted.len())
        } else if deleted.len() == 1 {
            format!(
                "Deleted {} {}",
                if deleted_dirs == 1 { "folder" } else { "file" },
                self.rel_path(&deleted[0])
            )
        } else if deleted_dirs > 0 && deleted_files > 0 {
            format!(
                "Deleted {} files and {} folders",
                deleted_files, deleted_dirs
            )
        } else if deleted_dirs > 0 {
            format!("Deleted {} folders", deleted_dirs)
        } else {
            format!("Deleted {} files", deleted_files)
        });
        self.focus = FocusArea::Explorer;
        self.schedule_session_save();
        self.refresh_git(cx);
    }

    fn reveal_active_file_in_explorer(&mut self) {
        let path = self
            .active
            .and_then(|idx| self.docs.get(idx))
            .and_then(|open| open.doc.path.clone());
        let Some(path) = path else {
            self.status_message = Some("No active file to reveal".into());
            return;
        };
        self.sidebar = SidebarView::Explorer;
        self.sidebar_visible = true;
        self.workspace.reveal(&path);
        self.select_explorer_single(&path);
        self.focus = FocusArea::Explorer;
    }

    /// Open the Explorer selection (or the active file outside Explorer)
    /// beside the current editor group, matching VS Code's `explorer.openToSide`.
    fn open_explorer_resource_to_side(&mut self) {
        let Some(path) = self.explorer_target_path() else {
            self.status_message = Some("Select a file to open to the side".into());
            return;
        };
        if path.is_dir() {
            self.status_message = Some("Folders cannot be opened in the editor".into());
            return;
        }
        self.sync_navigation_location(navigation::NavReason::Normal);
        let path = path.canonicalize().unwrap_or(path);
        let original_len = self.docs.len();
        let original_active = self.active;
        let idx = if let Some(i) = self
            .docs
            .iter()
            .position(|o| o.doc.path.as_deref() == Some(path.as_path()))
        {
            if !self.ensure_doc_hydrated(i) {
                self.status_message = Some(format!("Cannot open {}", path.display()));
                return;
            }
            i
        } else {
            match TextDocument::open(&path) {
                Ok(doc) => {
                    let idx = self.docs.len();
                    self.docs.push(OpenDoc::fresh(doc, 0.0, 0.0, None));
                    idx
                }
                Err(e) => {
                    self.status_message = Some(format!("Cannot open {}: {}", path.display(), e));
                    return;
                }
            }
        };
        if self.split.is_none() && original_len > 0 {
            self.split = Some(EditorSplit::single(
                (0..original_len).collect(),
                original_active.filter(|&i| i < original_len),
            ));
        }
        if let Some(split) = self.split.as_mut() {
            let group = split.active_group.min(split.groups.len().saturating_sub(1));
            let new_group = split.groups.len();
            split.split_group(group, Some(idx), SplitOrientation::Horizontal);
            split.active_group = new_group;
            split.sync_legacy();
        }
        self.active = Some(idx);
        self.active_webview = None;
        self.settings_open = false;
        self.keybindings_open = false;
        self.keybinding_recording = None;
        self.diff_editor = None;
        self.merge_editor = None;
        self.focus = FocusArea::Editor;
        self.find.index = 0;
        self.workspace.reveal(&path);
        if !self.char_measured {
            self.probe_attempts = 0;
        }
        self.schedule_session_save();
    }

    /// Resolve the Explorer resource used by cut/copy/paste. Only entries
    /// inside the open workspace folder are accepted.
    fn explorer_clipboard_targets(&self) -> Vec<PathBuf> {
        let Some(root) = self.workspace.root.as_deref() else {
            return Vec::new();
        };
        let candidates = if self.focus == FocusArea::Explorer {
            self.explorer_selected_paths()
        } else {
            self.explorer_target_path().into_iter().collect()
        };
        let mut targets = Vec::with_capacity(candidates.len());
        for path in candidates {
            let path = path.canonicalize().unwrap_or(path);
            if path.starts_with(root) && path.exists() && !targets.contains(&path) {
                targets.push(path);
            }
        }
        targets
    }

    /// Cut or copy the selected Explorer entries into the workbench clipboard.
    fn copy_explorer_selection(&mut self, cut: bool) {
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Open a folder first".into());
            return;
        };
        let targets: Vec<PathBuf> = self
            .explorer_clipboard_targets()
            .into_iter()
            .filter(|path| path != &root)
            .collect();
        if targets.is_empty() {
            let selected = self.explorer_selected_paths();
            if selected.iter().any(|path| path == &root) {
                self.status_message = Some("Cannot copy the workspace root".into());
            } else {
                self.status_message = Some("Select a file or folder first".into());
            }
            return;
        }
        let label = if cut { "Cut" } else { "Copied" };
        let status = if targets.len() == 1 {
            format!("{label} {}", self.rel_path(&targets[0]))
        } else {
            format!("{label} {} items", targets.len())
        };
        self.explorer_clipboard = Some(ExplorerClipboard { paths: targets, cut });
        self.status_message = Some(status);
    }

    fn cancel_explorer_cut(&mut self) {
        if self
            .explorer_clipboard
            .as_ref()
            .is_some_and(|clipboard| clipboard.cut)
        {
            self.explorer_clipboard = None;
            self.status_message = Some("Cut cancelled".into());
        }
    }

    /// Rebase editor/history paths after an Explorer move.
    fn apply_explorer_move(&mut self, old: &Path, new: &Path) {
        self.rename_open_docs_under_path(old, new);
        self.rename_closed_editors_under(old, new);
        for meta in self.deferred_docs.values_mut() {
            if meta.path == old {
                meta.path = new.to_path_buf();
            } else if let Ok(rel) = meta.path.strip_prefix(old) {
                meta.path = new.join(rel);
            }
        }
        self.rebase_explorer_selection(old, new);
    }

    /// Move or copy a batch of Explorer entries into `target_dir`. Copies and
    /// colliding moves get VS Code incremental names; moves rebase open
    /// editors and selection paths beneath the moved entries.
    fn transfer_explorer_entries(
        &mut self,
        sources: &[PathBuf],
        target_dir: &Path,
        copy: bool,
        verb: &str,
    ) -> ExplorerTransfer {
        let mode = self.settings.explorer_incremental_naming;
        let mut transfer = ExplorerTransfer::default();
        for source in sources {
            let source_name = source
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| source.display().to_string());
            if !copy {
                // A moved folder already handled in this batch covers its
                // descendants; stale paths were removed or moved externally.
                if !source.exists()
                    || transfer
                        .moved_sources
                        .iter()
                        .any(|moved| source != moved && source.starts_with(moved))
                {
                    transfer.dropped_sources.push(source.clone());
                    continue;
                }
                if source.parent() == Some(target_dir) {
                    continue;
                }
            }
            let destination = match self.workspace.paste_destination(source, target_dir, mode) {
                Ok(destination) => destination,
                Err(err) => {
                    transfer.error = Some(format!("Cannot {verb} {source_name}: {err}"));
                    break;
                }
            };
            let result = if copy {
                self.workspace.copy_entry(source, &destination)
            } else {
                self.workspace.move_entry(source, &destination)
            };
            match result {
                Ok(new_path) => {
                    if !copy {
                        self.apply_explorer_move(source, &new_path);
                        transfer.moved_sources.push(source.clone());
                    }
                    transfer.destinations.push(new_path);
                }
                Err(err) => {
                    transfer.error = Some(format!("Cannot {verb} {source_name}: {err}"));
                    break;
                }
            }
        }
        transfer
    }

    /// Paste the Explorer clipboard into the selected folder (or the parent
    /// of the selected file). Copies get VS Code incremental names; cuts move
    /// the entries and rebase any open editors beneath them.
    fn paste_explorer_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(clipboard) = self.explorer_clipboard.clone() else {
            self.status_message = Some("Nothing to paste".into());
            return;
        };
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Open a folder first".into());
            return;
        };
        let target_dir = self.explorer_new_parent().unwrap_or(root);
        let transfer = self.transfer_explorer_entries(
            &clipboard.paths,
            &target_dir,
            !clipboard.cut,
            "paste",
        );
        let pasted = transfer.destinations;
        let moved_sources = transfer.moved_sources;
        let dropped_sources = transfer.dropped_sources;
        let error = transfer.error;
        if clipboard.cut && (!moved_sources.is_empty() || !dropped_sources.is_empty()) {
            let covered = |path: &PathBuf| {
                moved_sources.contains(path)
                    || dropped_sources.contains(path)
                    || moved_sources
                        .iter()
                        .any(|moved| path != moved && path.starts_with(moved))
            };
            let remaining: Vec<PathBuf> = clipboard
                .paths
                .iter()
                .filter(|path| !covered(path))
                .cloned()
                .collect();
            self.explorer_clipboard = if remaining.is_empty() {
                None
            } else {
                Some(ExplorerClipboard {
                    paths: remaining,
                    cut: true,
                })
            };
        }
        if !pasted.is_empty() {
            self.workspace.reload();
            if target_dir.exists() {
                self.workspace.expand(&target_dir);
            }
            if let Some(last) = pasted.last().cloned() {
                self.workspace.reveal(&last);
                self.workspace.selected = Some(last);
            }
            self.explorer_selection = pasted.clone();
            self.explorer_selection_anchor = pasted.last().cloned();
            self.prune_explorer_selection_to_visible();
            self.focus = FocusArea::Explorer;
            self.schedule_session_save();
            self.refresh_git(cx);
        }
        if let Some(error) = error {
            self.status_message = Some(error);
            self.focus = FocusArea::Explorer;
        } else if pasted.len() == 1 {
            let label = if clipboard.cut { "Moved" } else { "Pasted" };
            self.status_message = Some(format!("{label} {}", self.rel_path(&pasted[0])));
        } else if pasted.len() > 1 {
            let label = if clipboard.cut { "Moved" } else { "Pasted" };
            self.status_message = Some(format!("{label} {} items", pasted.len()));
        } else if pasted.is_empty() {
            self.status_message = Some(if clipboard.cut {
                "Nothing to move".into()
            } else {
                "Nothing to paste".into()
            });
            self.focus = FocusArea::Explorer;
        }
    }

    /// Begin a potential drag from an Explorer tree row. The drag activates
    /// only after the pointer moves past a small threshold so plain clicks
    /// keep their existing select/open behavior.
    pub(crate) fn begin_explorer_drag(&mut self, path: &Path, x: f32, y: f32) {
        self.explorer_drag_suppress_click = false;
        let Some(root) = self.workspace.root.clone() else {
            self.explorer_drag = None;
            return;
        };
        if path == root
            || !path.starts_with(&root)
            || !path.exists()
            || !self.explorer_is_selected(path)
        {
            self.explorer_drag = None;
            return;
        }
        let sources: Vec<PathBuf> = self
            .explorer_selected_paths()
            .into_iter()
            .filter(|source| source != &root && source.starts_with(&root) && source.exists())
            .collect();
        if sources.is_empty() {
            self.explorer_drag = None;
            return;
        }
        let source_dirs: Vec<bool> = sources.iter().map(|source| source.is_dir()).collect();
        self.explorer_drag = Some(ExplorerDrag {
            sources,
            source_dirs,
            start: (x, y),
            pointer: (x, y),
            active: false,
            copy: false,
            drop_target: None,
        });
    }

    fn update_explorer_drag(
        &mut self,
        x: f32,
        y: f32,
        modifiers: Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.explorer_drag.as_ref() else {
            return;
        };
        let start = drag.start;
        let became_active = !drag.active
            && (x - start.0).powi(2) + (y - start.1).powi(2)
                >= EXPLORER_DRAG_THRESHOLD * EXPLORER_DRAG_THRESHOLD;
        if became_active {
            window.set_pointer_capture(cx);
            if let Some(drag) = self.explorer_drag.as_mut() {
                drag.active = true;
            }
        } else if !drag.active {
            if let Some(drag) = self.explorer_drag.as_mut() {
                drag.pointer = (x, y);
            }
            return;
        }
        let copy = modifiers.control || modifiers.alt;
        if let Some(drag) = self.explorer_drag.as_mut() {
            drag.pointer = (x, y);
            drag.copy = copy;
        }
        let target = self.explorer_drop_target_at(x, y, copy);
        if let Some(drag) = self.explorer_drag.as_mut() {
            drag.drop_target = target;
        }
    }

    fn explorer_drop_target_at(&self, x: f32, y: f32, copy: bool) -> Option<PathBuf> {
        let drag = self.explorer_drag.as_ref()?;
        let mut best: Option<(&PathBuf, f32)> = None;
        for row in &self.explorer_row_rects {
            let rect = &row.rect;
            if rect.w <= 0.0 || rect.h <= 0.0 {
                continue;
            }
            if x < rect.x || x > rect.x + rect.w || y < rect.y || y > rect.y + rect.h {
                continue;
            }
            let area = rect.w * rect.h;
            match best {
                Some((_, best_area)) if best_area <= area => {}
                _ => best = Some((&row.path, area)),
            }
        }
        let (target, _) = best?;
        if !target.is_dir() {
            return None;
        }
        let mut all_same_parent = !drag.sources.is_empty();
        for (index, source) in drag.sources.iter().enumerate() {
            if source == target {
                return None;
            }
            if drag.source_dirs.get(index).copied().unwrap_or(false)
                && target.starts_with(source)
            {
                return None;
            }
            if source.parent() != Some(target.as_path()) {
                all_same_parent = false;
            }
        }
        if !copy && all_same_parent {
            return None;
        }
        Some(target.clone())
    }

    /// Snapshot visible folder row rectangles from the last rendered frame
    /// while an Explorer drag is in flight. Event listeners cannot query
    /// arbitrary element bounds because the frame is lent out during dispatch.
    pub(super) fn capture_explorer_layout(&mut self, window: &Window) {
        self.explorer_row_rects.clear();
        let Some(root) = self.workspace.root.clone() else {
            return;
        };
        if let Some(bounds) = window.bounds_of("explorer-root-header") {
            self.explorer_row_rects.push(ExplorerRowRect {
                path: root,
                rect: TabRect::from_bounds(bounds),
            });
        }
        let rows = self.workspace.rows_shared();
        for row in rows.iter() {
            if !row.is_dir {
                continue;
            }
            let id = format!("tree-{}", self.rel_path(&row.path));
            if let Some(bounds) = window.bounds_of(&id) {
                self.explorer_row_rects.push(ExplorerRowRect {
                    path: row.path.clone(),
                    rect: TabRect::from_bounds(bounds),
                });
            }
        }
    }

    fn finish_explorer_drag(&mut self, cx: &mut Context<Self>) {
        self.explorer_row_rects.clear();
        let Some(drag) = self.explorer_drag.take() else {
            return;
        };
        if !drag.active {
            return;
        }
        self.explorer_drag_suppress_click = true;
        let Some(target_dir) = drag.drop_target else {
            return;
        };
        let copy = drag.copy;
        let transfer =
            self.transfer_explorer_entries(&drag.sources, &target_dir, copy, if copy { "copy" } else { "move" });
        let destinations = transfer.destinations;
        let error = transfer.error;
        if !destinations.is_empty() {
            self.workspace.reload();
            if target_dir.exists() {
                self.workspace.expand(&target_dir);
            }
            if let Some(last) = destinations.last().cloned() {
                self.workspace.reveal(&last);
                self.workspace.selected = Some(last);
            }
            self.explorer_selection = destinations.clone();
            self.explorer_selection_anchor = destinations.last().cloned();
            self.prune_explorer_selection_to_visible();
            self.focus = FocusArea::Explorer;
            self.schedule_session_save();
            self.refresh_git(cx);
        }
        if let Some(error) = error {
            self.status_message = Some(error);
        } else if destinations.len() == 1 {
            let label = if copy { "Copied" } else { "Moved" };
            self.status_message = Some(format!("{label} {}", self.rel_path(&destinations[0])));
        } else if destinations.len() > 1 {
            let label = if copy { "Copied" } else { "Moved" };
            self.status_message = Some(format!("{label} {} items", destinations.len()));
        } else {
            self.status_message = Some(if copy {
                "Nothing to copy".into()
            } else {
                "Nothing to move".into()
            });
        }
    }

    /// Reveal the Explorer selection or active editor file in the platform
    /// file manager, matching VS Code's `revealFileInOS`.
    fn reveal_resource_in_os(&mut self) {
        let Some(path) = self.explorer_target_path() else {
            self.status_message = Some("Select a file or folder to reveal".into());
            return;
        };
        if let Err(err) = os_open::reveal_in_os(&path) {
            self.status_message = Some(format!("Cannot reveal {}: {err}", path.display()));
        }
    }

    /// Resource used by Explorer-originated file commands: the selected item
    /// while the Explorer has focus, otherwise the active editor's file.
    fn explorer_target_path(&self) -> Option<PathBuf> {
        if self.focus == FocusArea::Explorer {
            self.workspace
                .selected
                .clone()
                .or_else(|| self.active_doc().and_then(|open| open.doc.path.clone()))
        } else {
            self.active_doc()
                .and_then(|open| open.doc.path.clone())
                .or_else(|| self.workspace.selected.clone())
        }
    }

    fn save_as_prompt(&mut self) {
        let Some(idx) = self.active else { return };
        if !self.ensure_doc_hydrated(idx) {
            return;
        }
        let suggested = match &self.docs[idx].doc.path {
            Some(p) => p.display().to_string(),
            None => self
                .workspace
                .root
                .as_ref()
                .map(|r| {
                    r.join(format!("untitled-{}.txt", self.untitled_counter.max(1)))
                        .display()
                        .to_string()
                })
                .unwrap_or_else(|| "untitled.txt".to_string()),
        };
        self.open_input(InputPurpose::SaveAs, "Save As", &suggested);
    }

    // ---- commands ---------------------------------------------------------

    pub fn execute_command(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.execute_command_with_args(id, &[], window, cx);
    }

    pub fn execute_command_with_args(
        &mut self,
        id: &str,
        args: &[Value],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active_version = self
            .active
            .and_then(|idx| self.docs.get(idx).map(|open| (idx, open.doc.version)));
        self.with_cursor_history(|this| this.execute_command_inner(id, args, window, cx));
        // Commands that mutate the active buffer (format, replace, transform,
        // LSP rename/actions) promote a preview tab just like typing does.
        if let Some((idx, version)) = active_version {
            if self
                .docs
                .get(idx)
                .is_some_and(|open| open.preview && open.doc.version != version)
            {
                self.docs[idx].preview = false;
            }
        }
    }

    fn execute_command_inner(
        &mut self,
        id: &str,
        args: &[Value],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.menu = None;
        self.editor_tab_menu = None;
        self.context_menu = None;
        let id = canonical_command_id(id);
        match id {
            "file.new" => self.new_untitled(),
            "file.open_file" => {
                let value = self
                    .active_doc()
                    .and_then(|open| open.doc.path.as_ref())
                    .map(|path| path.display().to_string())
                    .or_else(|| {
                        self.workspace
                            .root
                            .as_ref()
                            .map(|root| root.display().to_string())
                    })
                    .or_else(|| std::env::var("HOME").ok())
                    .unwrap_or_default();
                self.open_input(InputPurpose::OpenFile, "Open File", &value);
            }
            "file.open_folder" => {
                let value = self
                    .workspace
                    .root
                    .as_ref()
                    .map(|r| r.display().to_string())
                    .or_else(|| std::env::var("HOME").ok())
                    .unwrap_or_default();
                self.open_input(InputPurpose::OpenFolder, "Open Folder", &value);
            }
            "file.save" => self.save_active(),
            "file.save_as" => self.save_as_prompt(),
            "file.save_all" => self.save_all(),
            "workbench.action.toggleAutoSave" => {
                let next = match self.settings.auto_save.as_str() {
                    "afterDelay" | "onFocusChange" | "onWindowChange" => "off",
                    _ => "afterDelay",
                };
                if self.persist_user_setting(
                    "files.autoSave",
                    Value::String(next.to_string()),
                ) {
                    self.settings.auto_save = next.to_string();
                    if next != "afterDelay" && !self.autosave_seen.is_empty() {
                        self.autosave_seen.clear();
                    }
                }
            }
            "workbench.action.closeFolder" => self.request_close_folder(cx),
            "file.revert" => self.request_revert_file(),
            "file.duplicate" => self.prompt_active_file(InputPurpose::DuplicateActiveFile),
            "file.rename" => self.prompt_active_file(InputPurpose::RenameActiveFile),
            "file.close_editor" => {
                if self.diff_editor.is_some() {
                    self.close_diff_editor(cx);
                } else if self.merge_editor.is_some() {
                    self.close_merge_editor(cx);
                } else if self.keybindings_open {
                    self.keybindings_open = false;
                    self.keybinding_recording = None;
                    self.focus = FocusArea::Editor;
                } else if self.settings_open {
                    self.settings_open = false;
                    self.focus = FocusArea::Editor;
                } else if let Some(panel_id) = self.active_webview.clone() {
                    self.close_ext_webview(&panel_id, cx);
                } else if let Some(idx) = self.active {
                    self.request_close_tab(idx);
                }
            }
            "file.close_all" => self.request_close_all(),
            "file.close_saved" => self.request_close_saved(),
            "file.close_others" => self.request_close_others(),
            "file.close_to_right" => self.request_close_to_right(),
            "file.keep_editor" => self.keep_active_editor(),
            "file.pin_editor" => self.pin_active_editor(),
            "file.unpin_editor" => self.unpin_active_editor(),
            "file.unpin_all_editors" => self.unpin_all_editors(),
            "file.reopen_closed_editor" => self.reopen_closed_editor(),
            "file.reopen_with" => {
                self.open_reopen_with_picker();
            }
            "explorer.new_file" => self.prompt_explorer_new(false),
            "explorer.new_folder" => self.prompt_explorer_new(true),
            "explorer.rename" => self.prompt_explorer_rename(),
            "explorer.delete" => self.prompt_explorer_delete(),
            "explorer.refresh" => {
                self.workspace.reload();
                self.status_message = Some("Explorer refreshed".into());
            }
            "explorer.collapse_folders" => {
                self.workspace.collapse_all();
                self.prune_explorer_selection_to_visible();
            }
            "explorer.reveal_active_file" => self.reveal_active_file_in_explorer(),
            "explorer.open_to_side" => self.open_explorer_resource_to_side(),
            "explorer.reveal_in_os" => self.reveal_resource_in_os(),
            "explorer.copy_path" => self.copy_resource_path(false, window),
            "explorer.copy_relative_path" => self.copy_resource_path(true, window),
            "explorer.cut" => self.copy_explorer_selection(true),
            "explorer.copy" => self.copy_explorer_selection(false),
            "explorer.paste" => self.paste_explorer_clipboard(cx),
            "explorer.cancel_cut" => self.cancel_explorer_cut(),
            "edit.undo" => {
                if let Some(open) = self.active_doc_mut() {
                    open.doc.undo();
                }
                self.ensure_cursor_visible();
            }
            "edit.delete_line" => {
                self.multi_delete_lines();
                self.ensure_cursor_visible();
            }
            "edit.insert_line_above" => {
                if let Some(open) = self.active_doc_mut() {
                    open.doc.insert_line_above();
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.insert_line_below" => {
                if let Some(open) = self.active_doc_mut() {
                    open.doc.insert_line_below();
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.indent_lines" => {
                let changed = self.multi_shift_lines(false);
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.outdent_lines" => {
                let changed = self.multi_shift_lines(true);
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.move_line_up" => {
                self.multi_move_lines(false);
                self.ensure_cursor_visible();
            }
            "edit.move_line_down" => {
                self.multi_move_lines(true);
                self.ensure_cursor_visible();
            }
            "edit.copy_line_up" => {
                self.multi_copy_lines(false);
                self.ensure_cursor_visible();
            }
            "edit.copy_line_down" => {
                self.multi_copy_lines(true);
                self.ensure_cursor_visible();
            }
            "edit.duplicate_selection" => {
                let changed = self
                    .active_doc_mut()
                    .is_some_and(|open| open.doc.duplicate_selection());
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.transpose" => {
                let changed = self
                    .active_doc_mut()
                    .is_some_and(|open| open.doc.transpose());
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.delete_all_left" => {
                let changed = self
                    .active_doc_mut()
                    .is_some_and(|open| open.doc.delete_all_left());
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.delete_all_right" => {
                let changed = self
                    .active_doc_mut()
                    .is_some_and(|open| open.doc.delete_all_right());
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.delete_duplicate_lines" => {
                let changed = self
                    .active_doc_mut()
                    .is_some_and(|open| open.doc.delete_duplicate_lines());
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.sort_lines_ascending" => {
                let changed = self
                    .active_doc_mut()
                    .is_some_and(|open| open.doc.sort_lines(false));
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.sort_lines_descending" => {
                let changed = self
                    .active_doc_mut()
                    .is_some_and(|open| open.doc.sort_lines(true));
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.join_lines" => {
                let changed = self
                    .active_doc_mut()
                    .is_some_and(|open| open.doc.join_lines());
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.reverse_lines" => {
                let changed = self
                    .active_doc_mut()
                    .is_some_and(|open| open.doc.reverse_lines());
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.trim_trailing_whitespace" => {
                let trim_in_strings = self
                    .active
                    .map(|idx| {
                        self.doc_bool_setting(
                            idx,
                            "files.trimTrailingWhitespaceInRegexAndStrings",
                            self.settings.trim_trailing_whitespace_in_regex_and_strings,
                        )
                    })
                    .unwrap_or(self.settings.trim_trailing_whitespace_in_regex_and_strings);
                let changed = self
                    .active_doc_mut()
                    .is_some_and(|open| open.doc.trim_trailing_whitespace(&[], trim_in_strings));
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.transform_to_uppercase" => self.transform_case(CaseTransform::Upper, cx),
            "edit.transform_to_lowercase" => self.transform_case(CaseTransform::Lower, cx),
            "edit.transform_to_title_case" => self.transform_case(CaseTransform::Title, cx),
            "edit.transform_to_snake_case" => self.transform_case(CaseTransform::Snake, cx),
            "edit.transform_to_kebab_case" => self.transform_case(CaseTransform::Kebab, cx),
            "edit.transform_to_camel_case" => self.transform_case(CaseTransform::Camel, cx),
            "edit.transform_to_pascal_case" => self.transform_case(CaseTransform::Pascal, cx),
            "edit.redo" => {
                if let Some(open) = self.active_doc_mut() {
                    open.doc.redo();
                }
                self.ensure_cursor_visible();
            }
            "edit.cut" => {
                let text = self.editor_cut_text();
                if !text.is_empty() {
                    window.write_clipboard(&text);
                }
                self.ensure_cursor_visible();
            }
            "edit.copy" => {
                let text = self.editor_copy_text();
                if !text.is_empty() {
                    window.write_clipboard(&text);
                }
            }
            "edit.paste" => {
                if let Some(text) = window.read_clipboard() {
                    self.editor_paste_text(&text);
                    self.ensure_cursor_visible();
                }
            }
            "edit.find" => self.open_find(),
            "edit.replace" => self.open_find_replace(),
            "editor.action.nextMatchFindAction" => self.find_next_previous(1),
            "editor.action.previousMatchFindAction" => self.find_next_previous(-1),
            "edit.toggle_comment" => {
                let changed = self.multi_line_comment(LineCommentMode::Toggle);
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                } else {
                    self.status_message =
                        Some("Line comments are not supported for this language".into());
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "editor.action.addCommentLine" => {
                let changed = self.multi_line_comment(LineCommentMode::Add);
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                } else {
                    self.status_message =
                        Some("Line comments are not supported for this language".into());
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "editor.action.removeCommentLine" => {
                let changed = self.multi_line_comment(LineCommentMode::Remove);
                if changed {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "edit.toggle_block_comment" => {
                let changed = self
                    .active_doc()
                    .is_some_and(|open| open.doc.language.block_comment().is_some());
                let applied = self
                    .active_doc_mut()
                    .is_some_and(|open| open.doc.toggle_block_comment());
                if applied {
                    if let Some(open) = self.active_doc_mut() {
                        open.refresh_max_line_cols();
                    }
                } else if !changed {
                    self.status_message =
                        Some("Block comments are not supported for this language".into());
                }
                self.ensure_cursor_visible();
                self.lsp_after_editor_edit(None, cx);
            }
            "selection.select_all" => {
                if let Some(open) = self.active_doc_mut() {
                    open.doc.select_all();
                }
            }
            "cursorUndo" | "cursorRedo" => {
                let applied = if let Some(open) = self.active_doc_mut() {
                    if id == "cursorUndo" {
                        open.cursor_undo()
                    } else {
                        open.cursor_redo()
                    }
                } else {
                    false
                };
                if applied {
                    self.cursor_history_epoch = self.cursor_history_epoch.wrapping_add(1);
                    self.clamp_scroll();
                    self.schedule_session_save();
                }
            }
            "editor.action.addSelectionToNextFindMatch" => {
                self.add_selection_to_next_find_match();
                self.ensure_cursor_visible();
            }
            "editor.action.addSelectionToPreviousFindMatch" => {
                self.add_selection_to_previous_find_match();
                self.ensure_cursor_visible();
            }
            "editor.action.moveSelectionToNextFindMatch" => {
                self.move_selection_to_next_find_match();
                self.ensure_cursor_visible();
            }
            "editor.action.moveSelectionToPreviousFindMatch" => {
                self.move_selection_to_previous_find_match();
                self.ensure_cursor_visible();
            }
            "editor.action.focusNextCursor" => {
                self.focus_next_cursor();
                self.ensure_cursor_visible();
            }
            "editor.action.focusPreviousCursor" => {
                self.focus_previous_cursor();
                self.ensure_cursor_visible();
            }
            "editor.action.addCursorsToBottom" => {
                self.add_cursors_to_bottom();
                self.ensure_cursor_visible();
            }
            "editor.action.addCursorsToTop" => {
                self.add_cursors_to_top();
                self.ensure_cursor_visible();
            }
            "editor.action.selectHighlights" => {
                self.select_all_find_matches();
                self.ensure_cursor_visible();
            }
            "editor.action.insertCursorAtEndOfEachLineSelected" => {
                self.insert_cursor_at_end_of_each_line_selected();
                self.ensure_cursor_visible();
            }
            "view.command_palette" => self.open_palette(PaletteMode::Command),
            "view.quick_open" => self.open_palette(PaletteMode::QuickOpen),
            "view.next_editor" => self.cycle_editor(1),
            "view.prev_editor" => self.cycle_editor(-1),
            "view.split_editor" => self.split_editor_group(),
            "view.split_editor_down" => self.split_editor_group_down(),
            "view.close_editor_group" => self.close_editor_group(),
            "view.move_editor_to_next_group" => self.move_active_editor_to_adjacent_group(1),
            "view.move_editor_to_previous_group" => self.move_active_editor_to_adjacent_group(-1),
            "view.move_editor_to_new_group" => self.move_active_editor_to_new_group(),
            "view.toggle_sidebar" => {
                self.sidebar_visible = !self.sidebar_visible;
            }
            "breadcrumbs.toggle" => {
                let next = !self.settings.breadcrumbs;
                if self.persist_user_setting("breadcrumbs.enabled", Value::Bool(next)) {
                    self.settings.breadcrumbs = next;
                    self.ensure_cursor_visible();
                    self.clamp_scroll();
                }
            }
            "editor.action.toggleWordWrap" => {
                let base = self.settings.word_wrap;
                if let Some(open) = self.active_doc_mut() {
                    open.word_wrap_override = if open.word_wrap_override.is_some() {
                        None
                    } else {
                        Some(!base)
                    };
                }
                self.refresh_active_wrap();
                self.ensure_cursor_visible();
            }
            "editor.action.toggleMinimap" => {
                let next = !self.settings.minimap;
                if self.persist_user_setting("editor.minimap.enabled", Value::Bool(next)) {
                    self.settings.minimap = next;
                    self.refresh_active_wrap();
                    self.ensure_cursor_visible();
                    self.clamp_scroll();
                }
            }
            "workbench.action.toggleMenuBar" => {
                // Custom titlebars toggle between classic and compact; compact
                // hides the menu labels while keeping the title bar.
                let next = if self.settings.menu_bar_visible() {
                    "compact"
                } else {
                    "classic"
                };
                if self.persist_user_setting(
                    "window.menuBarVisibility",
                    Value::String(next.to_string()),
                ) {
                    self.settings.menu_bar_visibility = next.to_string();
                    if !self.settings.menu_bar_visible() {
                        self.menu = None;
                    }
                }
            }
            "workbench.action.toggleActivityBarVisibility" => {
                let next = !self.settings.activity_bar_visible;
                if self.persist_user_setting("workbench.activityBar.visible", Value::Bool(next)) {
                    self.settings.activity_bar_visible = next;
                }
            }
            "workbench.action.toggleStatusbarVisibility" => {
                let next = !self.settings.status_bar_visible;
                if self.persist_user_setting("workbench.statusBar.visible", Value::Bool(next)) {
                    self.settings.status_bar_visible = next;
                }
            }
            "workbench.action.toggleMaximizedPanel" => self.toggle_maximized_panel(),
            "workbench.action.toggleZenMode" => {
                self.zen_mode = !self.zen_mode;
                if self.zen_mode
                    && !matches!(
                        self.focus,
                        FocusArea::Editor | FocusArea::Input | FocusArea::Find | FocusArea::Palette
                    )
                {
                    self.focus = FocusArea::Editor;
                }
                self.ensure_cursor_visible();
                self.clamp_scroll();
            }
            "view.toggle_panel" => {
                if self.panel_visible {
                    self.hide_panel();
                    if matches!(self.focus, FocusArea::Terminal | FocusArea::DebugConsole | FocusArea::Chat) {
                        self.focus = FocusArea::Editor;
                    }
                } else {
                    self.panel_visible = true;
                }
            }
            "view.problems" => {
                self.panel_visible = true;
                self.panel_tab = PanelTab::Problems;
                if matches!(self.focus, FocusArea::Terminal | FocusArea::DebugConsole | FocusArea::Chat) {
                    self.focus = FocusArea::Editor;
                }
            }
            "view.output" => {
                self.panel_visible = true;
                self.panel_tab = PanelTab::Output;
                if matches!(self.focus, FocusArea::Terminal | FocusArea::DebugConsole | FocusArea::Chat) {
                    self.focus = FocusArea::Editor;
                }
            }
            "view.chat" => self.chat_open_with_args(args.first(), cx),
            "view.toggle_chat_sidebar" => self.chat_toggle_sidebar(cx),
            "view.debug_console" => self.debug_open_console(cx),
            "terminal.toggle" => {
                if self.panel_visible && self.panel_tab == PanelTab::Terminal {
                    self.hide_panel();
                    if matches!(self.focus, FocusArea::Terminal | FocusArea::Chat) {
                        self.focus = FocusArea::Editor;
                    }
                } else {
                    self.panel_visible = true;
                    self.panel_tab = PanelTab::Terminal;
                    self.ensure_terminal(cx);
                    self.focus = FocusArea::Terminal;
                }
            }
            "terminal.new" => {
                self.panel_visible = true;
                self.panel_tab = PanelTab::Terminal;
                self.restart_terminal(cx);
                self.focus = FocusArea::Terminal;
            }
            "terminal.new_with_profile" => {
                self.open_palette(PaletteMode::TerminalProfiles);
            }
            "terminal.select_default_profile" => {
                self.open_palette(PaletteMode::TerminalDefaultProfile);
            }
            "terminal.find" => {
                self.open_terminal_search(cx);
            }
            "view.explorer" => {
                self.sidebar = SidebarView::Explorer;
                self.sidebar_visible = true;
                self.focused_view = None;
            }
            "view.source_control" => {
                self.sidebar = SidebarView::SourceControl;
                self.sidebar_visible = true;
                self.focus = FocusArea::Explorer;
                self.focused_view = None;
                self.refresh_git(cx);
            }
            "git.refresh" => self.refresh_git(cx),
            "git.fetch" => self.run_git_action(git::GitAction::Fetch, cx),
            "git.pull" => self.run_git_action(git::GitAction::Pull, cx),
            "git.push" => self.run_git_action(git::GitAction::Push, cx),
            "git.stash" => {
                let message = self.scm_message.trim().to_string();
                self.run_git_action(git::GitAction::Stash(message), cx);
            }
            "git.stash_apply" => self.open_git_palette(PaletteMode::Stashes, cx),
            "git.stash_pop" => self.run_git_action(git::GitAction::StashPop, cx),
            "git.stash_drop" => self.open_git_palette(PaletteMode::StashDrop, cx),
            "git.create_branch" => self.open_new_branch_input(),
            "git.checkout" => self.open_git_palette(PaletteMode::Branches, cx),
            "git.merge" => self.open_git_palette(PaletteMode::MergeBranch, cx),
            "git.merge_abort" => self.run_git_action(git::GitAction::MergeAbort, cx),
            "git.rebase" => self.open_git_palette(PaletteMode::RebaseBranch, cx),
            "git.rebase_continue" => self.run_git_action(git::GitAction::RebaseContinue, cx),
            "git.rebase_skip" => self.run_git_action(git::GitAction::RebaseSkip, cx),
            "git.rebase_abort" => self.run_git_action(git::GitAction::RebaseAbort, cx),
            "view.search" => {
                self.sidebar = SidebarView::Search;
                self.sidebar_visible = true;
                self.focus = FocusArea::Search;
                self.focused_view = None;
                self.search_field = SearchField::Query;
            }
            "view.replace" => {
                self.sidebar = SidebarView::Search;
                self.sidebar_visible = true;
                self.focus = FocusArea::Search;
                self.focused_view = None;
                self.search_replace_open = true;
                self.search_field = SearchField::Replace;
            }
            "view.extensions" => {
                self.sidebar = SidebarView::Extensions;
                self.sidebar_visible = true;
                self.focus = FocusArea::ExtensionsSearch;
                self.focused_view = None;
            }
            "extensions.install_vsix" => {
                self.sidebar = SidebarView::Extensions;
                self.sidebar_visible = true;
                self.open_input(InputPurpose::InstallVsix, "Install from VSIX...", "");
            }
            "debug.open" => {
                self.sidebar = SidebarView::Run;
                self.sidebar_visible = true;
                self.focus = FocusArea::Explorer;
                self.focused_view = None;
                self.reload_debug_configs();
            }
            "debug.select_configuration" => self.debug_open_config_palette(),
            "debug.add_watch" => self.debug_prompt_add_watch(),
            "debug.open_launch" => self.debug_open_launch_json(window, cx),
            "debug.create_launch" => self.debug_create_launch_json(cx),
            "debug.remove_all_breakpoints" => self.debug_remove_all_breakpoints(cx),
            "run.start" => self.debug_run_start(false, cx),
            "run.run_without_debugging" => self.debug_run_start(true, cx),
            "run.stop" => self.debug_stop(cx),
            "run.restart" => self.debug_restart(cx),
            "debug.toggle_breakpoint" => self.debug_toggle_breakpoint_at_cursor(cx),
            "debug.add_inline_breakpoint" => {
                self.debug_add_inline_breakpoint_at_cursor(cx)
            }
            "debug.continue" => self.debug_continue(cx),
            "debug.pause" => self.debug_pause(cx),
            "debug.step_over" => self.debug_step_over(cx),
            "debug.step_into" => self.debug_step_into(cx),
            "debug.step_out" => self.debug_step_out(cx),
            "go.back" => self.go_back(),
            "go.forward" => self.go_forward(),
            "editor.action.marker.nextInFiles" => self.go_to_problem(true),
            "editor.action.marker.prevInFiles" => self.go_to_problem(false),
            "go.definition" => self.lsp_goto_definition(cx),
            "go.symbol" => self.lsp_request_symbols(cx),
            "go.workspace_symbol" => self.lsp_request_workspace_symbols(cx),
            "editor.completion" => self.lsp_trigger_completion(cx),
            "editor.action.inlineSuggest.trigger" => self.trigger_inline_completion(cx),
            "editor.hover" => self.lsp_request_hover(cx),
            "editor.signature_help" => self.lsp_trigger_signature_help(1, None, cx),
            "editor.format" => self.lsp_format_document(cx),
            "editor.format_selection" => self.lsp_format_selection(cx),
            "editor.rename" => self.lsp_rename_symbol(cx),
            "editor.references" => self.lsp_find_references(cx),
            "editor.code_action" => self.lsp_code_actions(cx),
            "editor.showCallHierarchy" | "editor.showIncomingCalls" => {
                self.lsp_show_call_hierarchy(HierarchyDirection::Incoming, cx)
            }
            "editor.showOutgoingCalls" => {
                self.lsp_show_call_hierarchy(HierarchyDirection::Outgoing, cx)
            }
            "editor.showTypeHierarchy" | "editor.showSupertypes" => {
                self.lsp_show_type_hierarchy(HierarchyDirection::Supertypes, cx)
            }
            "editor.showSubtypes" => {
                self.lsp_show_type_hierarchy(HierarchyDirection::Subtypes, cx)
            }
            "editor.toggle_fold" => self.toggle_fold_at_cursor(),
            "editor.fold" => self.fold_at_cursor(),
            "editor.unfold" => self.unfold_at_cursor(),
            "editor.fold_recursively" => self.fold_recursively_at_cursor(),
            "editor.unfold_recursively" => self.unfold_recursively_at_cursor(),
            "editor.toggle_fold_recursively" => self.toggle_fold_recursively_at_cursor(),
            "editor.fold_all" => self.fold_all(),
            "editor.unfold_all" => self.unfold_all(),
            "editor.fold_all_except" => self.fold_all_except_cursor(),
            "editor.unfold_all_except" => self.unfold_all_except_cursor(),
            "editor.fold_level_1" => self.fold_level(1),
            "editor.fold_level_2" => self.fold_level(2),
            "editor.fold_level_3" => self.fold_level(3),
            "editor.fold_level_4" => self.fold_level(4),
            "editor.fold_level_5" => self.fold_level(5),
            "editor.fold_level_6" => self.fold_level(6),
            "editor.fold_level_7" => self.fold_level(7),
            "editor.goto_parent_fold" => self.goto_parent_fold(),
            "editor.goto_previous_fold" => self.goto_previous_fold(),
            "editor.goto_next_fold" => self.goto_next_fold(),
            "editor.create_manual_fold" => self.create_manual_fold_from_selection(),
            "editor.remove_manual_folds" => self.remove_manual_folding_ranges(),
            "editor.fold_all_marker_regions" => self.fold_all_marker_regions(),
            "editor.unfold_all_marker_regions" => self.unfold_all_marker_regions(),
            "editor.fold_all_block_comments" => self.fold_all_block_comments(),
            "editor.toggle_import_fold" => self.toggle_import_fold(),
            "expandLineSelection" => self.expand_line_selection(),
            "editor.expand_selection_range" => self.expand_selection_range(cx),
            "editor.shrink_selection_range" => self.shrink_selection_range(cx),
            "editor.action.insertCursorAbove" | "editor.add_cursor_above" => {
                self.add_cursor_vertical(-1)
            }
            "editor.action.insertCursorBelow" | "editor.add_cursor_below" => {
                self.add_cursor_vertical(1)
            }
            "go.to_line" => self.open_input(InputPurpose::GoToLine, "Go to Line/Column", ""),
            "go.line_start" => self.editor_motion(crate::model::document::Motion::Home, false),
            "go.line_end" => self.editor_motion(crate::model::document::Motion::End, false),
            "editor.action.jumpToBracket" => self.jump_to_bracket(),
            "editor.action.selectToBracket" => self.select_to_bracket(),
            "diff.compare_saved" => self.diff_compare_saved(cx),
            "diff.compare_clipboard" => self.diff_compare_clipboard(window, cx),
            "diff.next_hunk" => self.diff_next_hunk(cx),
            "diff.prev_hunk" => self.diff_prev_hunk(cx),
            "diff.accept_left" => self.diff_accept_left_into_right(cx),
            "diff.accept_right" => self.diff_accept_right_into_left(cx),
            "diff.swap_sides" => self.diff_swap_sides(cx),
            "diff.toggle_inline" => self.diff_toggle_inline(cx),
            "diff.close" => self.close_diff_editor(cx),
            "merge.next_conflict" => self.merge_next_conflict(cx),
            "merge.prev_conflict" => self.merge_prev_conflict(cx),
            "merge.accept_current" => self.merge_accept_current(cx),
            "merge.accept_incoming" => self.merge_accept_incoming(cx),
            "merge.accept_both" => self.merge_accept_both(cx),
            "merge.accept_base" => self.merge_accept_base(cx),
            "merge.accept_all_current" => self.merge_accept_all(
                crate::model::diff::MergeChoice::Current,
                cx,
            ),
            "merge.accept_all_incoming" => self.merge_accept_all(
                crate::model::diff::MergeChoice::Incoming,
                cx,
            ),
            "merge.toggle_base" => self.merge_toggle_base(cx),
            "merge.complete" => self.merge_complete(cx),
            "merge.save" => self.merge_save_result(cx),
            "merge.close" => self.close_merge_editor(cx),
            "preferences.open_settings" => {
                let path = user_settings_path(&self.config_dir);
                if !path.exists() {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&path, "{\n    \"workbench.colorTheme\": \"Dark Modern\"\n}\n");
                }
                self.load_file(&path);
            }
            "preferences.open_settings_ui" | "preferences.settings" => {
                // `workbench.action.openSettings` canonicalizes here and may
                // carry a query (including command URIs), so consume it here.
                self.settings_query =
                    settings::open_settings_query_arg(args).unwrap_or_default();
                self.open_settings_view(cx);
            }
            "workbench.action.debug.selectandstart" => {
                let debug_type = args
                    .first()
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                self.debug_select_and_start(debug_type);
            }
            "preferences.open_workspace_settings" => {
                if let Some(root) = self.workspace.root.clone() {
                    let path = crate::model::settings::workspace_settings_path(&root);
                    if !path.exists() {
                        if let Some(parent) = path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let _ = std::fs::write(&path, "{\n}\n");
                    }
                    self.load_file(&path);
                } else {
                    self.status_message = Some("Open a folder first".into());
                }
            }
            "preferences.open_keybindings_ui" => {
                self.open_keybindings_view(cx);
            }
            "preferences.open_keybindings" => {
                let path = user_keybindings_path(&self.config_dir);
                if !path.exists() {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&path, "[\n]\n");
                }
                self.load_file(&path);
            }
            "preferences.color_theme" => {
                self.open_palette(PaletteMode::ColorTheme);
            }
            "preferences.icon_theme" => {
                self.open_palette(PaletteMode::IconTheme);
            }
            "help.about" => {
                self.status_message = Some(format!(
                    "bucode {} — native code editor built on BUI (Rust)",
                    env!("CARGO_PKG_VERSION")
                ));
            }
            _ => {
                if self.exthost_ready && self.exthost.is_some() {
                    self.run_extension_command_with_args(id, args.to_vec(), cx);
                } else {
                    self.status_message = Some(format!("Unknown command: {id}"));
                }
            }
        }
        cx.notify();
    }

    fn transform_case(&mut self, kind: CaseTransform, cx: &mut Context<Self>) {
        let changed = self
            .active_doc_mut()
            .is_some_and(|open| open.doc.transform_case(kind));
        if changed {
            if let Some(open) = self.active_doc_mut() {
                open.refresh_max_line_cols();
            }
            self.ensure_cursor_visible();
            self.lsp_after_editor_edit(None, cx);
        }
    }

    // ---- input prompts ----------------------------------------------------

    fn open_input(&mut self, purpose: InputPurpose, title: &str, value: &str) {
        self.cancel_ext_ui_prompts();
        if !matches!(
            purpose,
            InputPurpose::NewFile
                | InputPurpose::NewFolder
                | InputPurpose::RenameExplorerEntry
        ) {
            self.explorer_prompt = None;
        }
        if !matches!(
            purpose,
            InputPurpose::DuplicateActiveFile | InputPurpose::RenameActiveFile
        ) {
            self.active_file_prompt = None;
        }
        if purpose != InputPurpose::DebugSetVariable {
            self.debug.set_variable_target = None;
        }
        if purpose != InputPurpose::DebugEditWatch {
            self.debug.edit_watch_target = None;
        }
        if purpose != InputPurpose::DebugLaunchInput {
            self.debug_cancel_pending_launch();
        }
        if purpose != InputPurpose::DebugFunctionCondition {
            self.debug.function_condition_target = None;
        }
        self.overlay = Overlay::Input(InputState {
            title: title.to_string(),
            value: value.to_string(),
            cursor: value.chars().count(),
            anchor: None,
            placeholder: "Type a value and press Enter".to_string(),
            purpose,
            password: false,
            validation_message: None,
        });
        self.focus = FocusArea::Input;
    }

    fn reopen_input_with_validation(
        &mut self,
        purpose: InputPurpose,
        title: &str,
        value: &str,
        placeholder: &str,
        message: &str,
    ) {
        self.overlay = Overlay::Input(InputState {
            title: title.to_string(),
            value: value.to_string(),
            cursor: value.chars().count(),
            anchor: None,
            placeholder: placeholder.to_string(),
            purpose,
            password: false,
            validation_message: (!message.is_empty()).then(|| message.to_string()),
        });
        self.focus = FocusArea::Input;
    }

    fn submit_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.with_cursor_history(|this| this.submit_input_inner(window, cx));
    }

    fn submit_input_inner(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Overlay::Input(state) = std::mem::replace(&mut self.overlay, Overlay::None) else {
            return;
        };
        if let Some(request_id) = self.ext_input_request.take() {
            self.respond_ext_ui(request_id, Value::String(state.value));
            self.focus = FocusArea::Editor;
            cx.notify();
            return;
        }
        let value = state.value.trim().to_string();
        self.focus = FocusArea::Editor;
        match state.purpose {
            InputPurpose::InstallVsix => {
                if value.is_empty() {
                    return;
                }
                let path = expand_home(&value);
                self.sidebar = SidebarView::Extensions;
                self.sidebar_visible = true;
                self.install_vsix_path(&path, cx);
            }
            InputPurpose::OpenFile => {
                if value.is_empty() {
                    return;
                }
                let raw = expand_home(&value);
                let path = if raw.is_absolute() {
                    raw
                } else if let Some(root) = self.workspace.root.as_ref() {
                    root.join(raw)
                } else {
                    raw
                };
                if path.is_dir() {
                    self.status_message =
                        Some(format!("Cannot open {}: is a directory", path.display()));
                    return;
                }
                self.load_file(&path);
            }
            InputPurpose::OpenFolder => {
                if value.is_empty() {
                    return;
                }
                let path = expand_home(&value);
                // Flush the outgoing workspace's session before changing roots
                // so its tabs and breakpoints stay associated with it.
                if self.session_dirty {
                    self.save_session_now();
                }
                self.lsp_shutdown_all();
                match self.workspace.open(path.clone()) {
                    Ok(()) => {
                        self.close_all_now_with_backups(true);
                        // `close_all_now` schedules a save; the root already
                        // changed, so suppress that until the new session is
                        // restored or its initial save is scheduled below.
                        self.session_dirty = false;
                        self.sidebar = SidebarView::Explorer;
                        self.sidebar_visible = true;
                        self.focus = FocusArea::Editor;
                        self.status_message =
                            Some(format!("Opened folder {}", self.workspace.root_name));
                        self.find = FindState::default();
                        self.git_root = None;
                        self.git_status = GitStatus::default();
                        self.git_branches.clear();
                        self.scm_amend = false;
                        self.scm_more_open = false;
                        self.scm_message.clear();
                        self.scm_collapsed_folders.clear();
                        self.active_webview = None;
                        self.settings_open = false;
                        self.keybindings_open = false;
                        self.keybinding_recording = None;
                        self.diff_editor = None;
                        self.merge_editor = None;
                        self.reset_exthost_for_workspace();
                        self.closed_editors.clear();
                        self.navigation.clear();
                        self.pending_save_all = false;
                        self.reload_config();
                        self.debug_stop(cx);
                        let state = load_session(&self.config_dir, self.workspace.root.as_deref());
                        self.restore_session(state.as_ref());
                        self.restore_debug_breakpoints_from(state.as_ref());
                        self.refresh_launch_configs();
                        self.session_dirty = false;
                        self.schedule_session_save();
                    }
                    Err(e) => {
                        self.status_message = Some(format!("Cannot open folder: {e}"));
                    }
                }
            }
            InputPurpose::SaveAs => {
                if value.is_empty() {
                    return;
                }
                if let Some(idx) = self.active {
                    if !self.ensure_doc_hydrated(idx) {
                        return;
                    }
                }
                let path = expand_home(&value);
                let was_new = self
                    .active
                    .and_then(|i| self.docs.get(i))
                    .is_some_and(|o| o.doc.path.is_none());
                let active_idx = self.active;
                let old_path = active_idx
                    .and_then(|i| self.docs.get(i))
                    .and_then(|o| o.doc.path.clone());
                let old_untitled = active_idx
                    .and_then(|i| self.docs.get(i))
                    .filter(|open| open.doc.path.is_none())
                    .and_then(|open| open.untitled.clone());
                let old_lang = active_idx
                    .and_then(|i| self.docs.get(i))
                    .map(|o| o.doc.language);
                if let Some(idx) = active_idx {
                    self.run_save_participants(idx, false);
                }
                let mut saved = false;
                if let Some(open) = self.active_doc_mut() {
                    match open.doc.save_as(path.clone()) {
                        Ok(()) => {
                            open.untitled = None;
                            self.status_message = Some(format!("Saved {}", open.doc.name()));
                            saved = true;
                        }
                        Err(e) => {
                            self.status_message = Some(format!("Save failed: {e}"));
                        }
                    }
                }
                if saved {
                    if let Some(old) = old_path.as_deref() {
                        if old != path.as_path() {
                            self.remove_backup_for_path(old);
                        }
                    }
                    if let Some(idx) = active_idx {
                        if let Some(open) = self.docs.get_mut(idx) {
                            open.backup_version = None;
                        }
                    }
                    self.navigation
                        .remap_saved_as(old_path.as_deref(), old_untitled.as_deref(), &path);
                    if was_new {
                        self.workspace.reload();
                        self.workspace.reveal(&path);
                    }
                    if let (Some(old_path), Some(old_lang)) = (old_path, old_lang) {
                        if old_path != path {
                            self.lsp_did_close(&old_path, old_lang);
                            if let Some(host) = self.exthost.clone() {
                                host.did_close(old_path.clone());
                            }
                            self.ext_open_docs.remove(&old_path);
                        }
                    }
                    if let Some(idx) = active_idx {
                        self.lsp_did_open(idx);
                    }
                    self.on_saved_path(&path);
                    self.lsp_did_save(&path);
                    self.exthost_did_save(&path);
                    self.schedule_session_save();
                }
                if self.pending_save_all {
                    if saved {
                        self.save_all_step();
                    } else {
                        self.pending_save_all = false;
                    }
                }
            }
            InputPurpose::NewFile | InputPurpose::NewFolder => {
                let is_dir = matches!(state.purpose, InputPurpose::NewFolder);
                self.submit_explorer_new(is_dir, &value);
            }
            InputPurpose::RenameExplorerEntry => {
                self.submit_explorer_rename(&value, cx);
            }
            InputPurpose::DuplicateActiveFile | InputPurpose::RenameActiveFile => {
                self.submit_active_file(state.purpose, &state.value, cx);
            }
            InputPurpose::TerminalShell => {
                let value = if value.is_empty() {
                    "$SHELL".to_string()
                } else {
                    value
                };
                let scope = self.settings_scope;
                self.write_setting_in_scope(
                    scope,
                    "bucode.terminalShell",
                    serde_json::Value::String(value),
                    cx,
                );
            }
            InputPurpose::NewBranch => {
                if !value.trim().is_empty() {
                    self.run_git_action(
                        git::GitAction::CreateBranch(value.trim().to_string()),
                        cx,
                    );
                }
            }
            InputPurpose::RenameSymbol => {
                self.lsp_submit_rename(&value);
            }
            InputPurpose::DebugWatch => {
                self.debug_add_watch(&value, cx);
            }
            InputPurpose::DebugEditWatch => {
                self.debug_submit_edit_watch(&value, cx);
            }
            InputPurpose::DebugSetVariable => {
                let raw_value = state.value;
                self.debug_submit_set_variable(&raw_value, cx);
            }
            InputPurpose::DebugLaunchInput => {
                let raw_value = state.value;
                self.debug_submit_launch_input(&raw_value, cx);
            }
            InputPurpose::DebugFunctionBreakpoint => {
                self.debug_add_function_breakpoint(&value, cx);
            }
            InputPurpose::DebugFunctionCondition => {
                let raw_value = state.value;
                self.debug_submit_function_condition(&raw_value, cx);
            }
            InputPurpose::DebugDataBreakpoint => {
                self.debug_add_data_breakpoint_by_name(&value, cx);
            }
            InputPurpose::GoToLine => {
                let mut parts = value.split([':', ',']);
                let line: usize = parts.next().unwrap_or("").trim().parse().unwrap_or(1);
                let col: usize = parts
                    .next()
                    .and_then(|p| p.trim().parse().ok())
                    .unwrap_or(1);
                if let Some(open) = self.active_doc_mut() {
                    let line = line
                        .saturating_sub(1)
                        .min(open.doc.line_count().saturating_sub(1));
                    let pos = crate::model::document::Position::new(line, col.saturating_sub(1));
                    open.doc.set_cursor(pos, false);
                }
                self.ensure_cursor_visible();
            }
            InputPurpose::OutputFilter => {
                self.set_output_filter(state.value);
            }
            InputPurpose::ExtensionInput => {}
        }
        let _ = window;
        cx.notify();
    }

    // ---- geometry / scrolling ---------------------------------------------

    pub fn editor_viewport(&self) -> (f32, f32, f32, f32) {
        (
            self.geom.vp_x,
            self.geom.vp_y,
            self.geom.vp_w,
            self.geom.vp_h,
        )
    }

    fn wrap_cols_for_viewport(&self, idx: usize) -> usize {
        let minimap = self.doc_bool_setting(idx, "editor.minimap.enabled", self.settings.minimap);
        let minimap_w = if minimap { 70.0 } else { 0.0 };
        let available = (self.geom.vp_w - self.gutter_w - TEXT_PAD - 14.0 - minimap_w).max(40.0);
        ((available / self.char_w).floor() as usize).max(8)
    }

    pub(crate) fn titlebar_shown(&self) -> bool {
        !self.zen_mode
    }

    pub(crate) fn tabs_visible(&self) -> bool {
        !self.zen_mode
    }

    pub(crate) fn breadcrumbs_visible_for(&self, idx: Option<usize>) -> bool {
        let enabled = idx
            .map(|idx| self.doc_bool_setting(idx, "breadcrumbs.enabled", self.settings.breadcrumbs))
            .unwrap_or(self.settings.breadcrumbs);
        enabled && !self.zen_mode
    }

    pub(crate) fn breadcrumbs_visible(&self) -> bool {
        self.breadcrumbs_visible_for(self.active)
    }

    pub(crate) fn activity_bar_shown(&self) -> bool {
        self.settings.activity_bar_visible && !self.zen_mode
    }

    pub(crate) fn sidebar_shown(&self) -> bool {
        self.sidebar_visible && !self.zen_mode
    }

    pub(crate) fn panel_shown(&self) -> bool {
        self.panel_visible && !self.zen_mode
    }

    pub(crate) fn chat_sidebar_shown(&self) -> bool {
        self.chat_sidebar_visible && !self.zen_mode
    }

    pub(crate) fn status_bar_shown(&self) -> bool {
        self.settings.status_bar_visible && !self.zen_mode
    }

    fn status_bar_height(&self) -> f32 {
        if self.status_bar_shown() {
            STATUS_H
        } else {
            0.0
        }
    }

    fn activity_bar_width(&self) -> f32 {
        if self.activity_bar_shown() {
            ACTIVITY_W
        } else {
            0.0
        }
    }

    /// VS Code language id for a document, used for `"[lang]"` settings.
    fn doc_language_id(&self, idx: usize) -> Option<&'static str> {
        self.docs.get(idx).and_then(|open| open.doc.language.lsp_id())
    }

    /// Resolve a boolean-like setting, honoring language-specific overrides
    /// from `"[rust]": { ... }` for the given document.
    pub fn doc_bool_setting(&self, idx: usize, key: &str, base: bool) -> bool {
        self.doc_language_id(idx)
            .and_then(|lang| self.settings.language_bool(lang, key))
            .unwrap_or(base)
    }

    /// Whether the given document currently wraps, including a transient
    /// per-model override from Toggle Word Wrap and language overrides.
    pub fn doc_word_wrap(&self, idx: usize) -> bool {
        self.docs
            .get(idx)
            .and_then(|open| open.word_wrap_override)
            .unwrap_or_else(|| {
                self.doc_bool_setting(idx, "editor.wordWrap", self.settings.word_wrap)
            })
    }

    /// Rebuild the active document's wrap/fold layout when the document
    /// version, viewport width, wrap setting, folds, or fold ranges changed.
    /// Also refreshes fold ranges and auto-unfolds any range hiding the cursor.
    pub fn refresh_active_wrap(&mut self) {
        let Some(idx) = self.active else { return };
        let line_count = self.docs[idx].doc.line_count();
        let version = self.docs[idx].doc.version;
        let too_large = line_count > crate::model::viewmap::MAX_WRAP_LINES;
        if self.exthost_ready
            && self.docs[idx].semantic_tokens_requested_version != Some(version)
        {
            if let Some(path) = self.docs[idx].doc.path.clone() {
                self.docs[idx].semantic_tokens_requested_version = Some(version);
                if line_count <= crate::model::syntax::MAX_SYNTAX_LINES {
                    let pending = ExtLanguagePending::SemanticTokens {
                        path: path.clone(),
                        version,
                    };
                    self.request_ext_language("semanticTokens", &path, None, pending);
                }
            }
        }
        if self.exthost_ready
            && self.docs[idx].inlay_hints_requested_version != Some(version)
        {
            if let Some(path) = self.docs[idx].doc.path.clone() {
                self.docs[idx].inlay_hints_requested_version = Some(version);
                if line_count <= crate::model::syntax::MAX_SYNTAX_LINES {
                    let pending = ExtLanguagePending::InlayHints {
                        path: path.clone(),
                        version,
                    };
                    self.request_ext_language("inlayHint", &path, None, pending);
                }
            }
        }
        if self.exthost_ready && self.docs[idx].code_lenses_requested_version != Some(version) {
            if let Some(path) = self.docs[idx].doc.path.clone() {
                self.docs[idx].code_lenses_requested_version = Some(version);
                if line_count <= crate::model::syntax::MAX_SYNTAX_LINES {
                    let pending = ExtLanguagePending::CodeLenses {
                        path: path.clone(),
                        version,
                    };
                    self.request_ext_language("codeLens", &path, None, pending);
                }
            }
        }
        if !too_large
            && self.exthost_ready
            && self.docs[idx].ext_folds_requested_version != Some(version)
        {
            if let Some(path) = self.docs[idx].doc.path.clone() {
                self.docs[idx].ext_folds_requested_version = Some(version);
                let pending = ExtLanguagePending::FoldingRanges {
                    path: path.clone(),
                    version,
                };
                self.request_ext_language("foldingRange", &path, None, pending);
            }
        }
        if self.docs[idx].fold_ranges_version != Some(version) {
            let lang = self.docs[idx].doc.language;
            let can_reuse = self.docs[idx].fold_ranges_version.is_some()
                && !too_large
                && fold_edit_preserves_ranges(lang, self.docs[idx].doc.changes());
            if can_reuse {
                self.docs[idx].fold_ranges_version = Some(version);
            } else {
                let ext_ranges = self.docs[idx]
                    .extension_folds
                    .as_ref()
                    .filter(|(cached_version, _)| *cached_version == version)
                    .map(|(_, ranges)| ranges.clone());
                let provider_ranges = if self.docs[idx].provider_fold_ranges_version == Some(version) {
                    self.docs[idx].provider_fold_ranges.clone()
                } else {
                    Vec::new()
                };
                let line_count = self.docs[idx].doc.line_count();
                if too_large {
                    self.docs[idx].manual_fold_ranges.clear();
                } else {
                    let open = &mut self.docs[idx];
                    shift_manual_folds(
                        &mut open.manual_fold_ranges,
                        open.doc.changes(),
                        line_count,
                    );
                }
                let manual_ranges = self.docs[idx].manual_fold_ranges.clone();
                let ranges = if too_large {
                    Vec::new()
                } else {
                    let mut base = crate::model::viewmap::detect_folds(&self.docs[idx].doc);
                    if let Some(ranges) = ext_ranges {
                        base.extend(ranges);
                    }
                    base.extend(provider_ranges);
                    base.extend(manual_ranges);
                    merge_fold_ranges(base)
                };
                let open = &mut self.docs[idx];
                open.fold_ranges = ranges;
                open.fold_ranges_version = Some(version);
                open.folds.retain(|s| {
                    open.fold_ranges
                        .binary_search_by_key(s, |r| r.0)
                        .is_ok_and(|i| open.fold_ranges[i].1 > *s)
                });
            }
        }
        if too_large && !self.docs[idx].folds.is_empty() {
            self.docs[idx].folds.clear();
        }
        // Auto-unfold any range that hides the cursor line so navigation into
        // a folded region reveals it.
        let cursor_line = self.docs[idx].doc.cursor().line;
        let open = &mut self.docs[idx];
        if !open.folds.is_empty() {
            let hidden: Vec<usize> = open
                .folds
                .iter()
                .copied()
                .filter(|s| {
                    open.fold_ranges
                        .binary_search_by_key(s, |r| r.0)
                        .is_ok_and(|i| {
                            let (rs, re) = open.fold_ranges[i];
                            rs < cursor_line && cursor_line <= re
                        })
                })
                .collect();
            for s in hidden {
                open.folds.remove(&s);
            }
        }
        let word_wrap = self.doc_word_wrap(idx);
        let enabled = !too_large
            && (word_wrap || !self.docs[idx].folds.is_empty());
        if !enabled {
            if self.docs[idx].wrap.is_some() {
                self.docs[idx].wrap = None;
                self.docs[idx].wrap_key = None;
            }
            return;
        }
        let cols = if word_wrap {
            self.wrap_cols_for_viewport(idx)
        } else {
            usize::MAX
        };
        let folds_hash = {
            let mut keys: Vec<usize> = self.docs[idx].folds.iter().copied().collect();
            keys.sort_unstable();
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for k in keys {
                h ^= k as u64;
                h = h.wrapping_mul(0x100_0000_01b3);
            }
            h
        };
        let key = (version, cols, folds_hash);
        if self.docs[idx].wrap_key == Some(key) && self.docs[idx].wrap.is_some() {
            return;
        }
        let has_inlays = word_wrap
            && !self.docs[idx].inlay_hints_by_line.is_empty()
            && self.docs[idx]
                .inlay_hints
                .as_ref()
                .is_some_and(|(hint_version, _)| *hint_version == version);
        let layout = if has_inlays {
            let mut widths: HashMap<usize, Vec<(usize, usize)>> = HashMap::new();
            for (line, hints) in &self.docs[idx].inlay_hints_by_line {
                let mut entries: Vec<(usize, usize)> = hints
                    .iter()
                    .map(|hint| (hint.col, editor::inlay_width(hint)))
                    .collect();
                if entries.is_empty() {
                    continue;
                }
                entries.sort_unstable_by_key(|entry| entry.0);
                widths.insert(*line, entries);
            }
            crate::model::viewmap::WrapLayout::build_with_inlay_widths(
                &self.docs[idx].doc,
                cols,
                &self.docs[idx].fold_ranges,
                &self.docs[idx].folds,
                &widths,
            )
        } else {
            crate::model::viewmap::WrapLayout::build(
                &self.docs[idx].doc,
                cols,
                &self.docs[idx].fold_ranges,
                &self.docs[idx].folds,
            )
        };
        self.docs[idx].wrap = Some(layout);
        self.docs[idx].wrap_key = Some(key);
    }

    /// Drop cached extension language-provider data so the next render
    /// re-requests it (used when the extension host starts, restarts or exits).
    pub(super) fn reset_extension_folds(&mut self) {
        self.highlight_requested = None;
        self.link_requested = None;
        self.linked_editing_requested = None;
        self.color_requested = None;
        self.fold_ranges_requested = None;
        for open in &mut self.docs {
            open.extension_folds = None;
            open.ext_folds_requested_version = None;
            open.semantic_tokens = None;
            open.semantic_tokens_requested_version = None;
            open.semantic_tokens_result_id = None;
            open.semantic_tokens_raw = None;
            open.semantic_tokens_by_line.clear();
            open.inlay_hints = None;
            open.inlay_hints_requested_version = None;
            open.inlay_hints_by_line.clear();
            open.code_lenses = None;
            open.code_lenses_requested_version = None;
            open.code_lenses_by_line.clear();
            open.doc_highlights.clear();
            open.doc_links.clear();
            open.doc.clear_linked_editing();
            open.color_infos.clear();
            open.provider_fold_ranges.clear();
            open.provider_fold_ranges_version = None;
            open.fold_ranges_version = None;
            open.wrap_key = None;
        }
    }

    /// Whether a foldable range starts on logical line `line`.
    pub fn foldable_at_line(&self, line: usize) -> bool {
        self.active_doc()
            .map(|o| {
                o.fold_ranges
                    .binary_search_by_key(&line, |r| r.0)
                    .is_ok_and(|i| o.fold_ranges[i].1 > line)
            })
            .unwrap_or(false)
    }

    /// Refresh the active document's fold ranges and annotate nesting levels.
    fn active_fold_regions(&mut self) -> Option<(usize, Vec<FoldRegion>)> {
        self.refresh_active_wrap();
        let idx = self.active?;
        let regions = fold_regions(&self.docs[idx].fold_ranges);
        Some((idx, regions))
    }

    /// Start lines of the active editor's primary and extra selections/cursors.
    fn fold_selection_lines(&self) -> Vec<usize> {
        let Some(open) = self.active_doc() else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        let primary = open
            .doc
            .selected_range()
            .map(|(start, _)| start.line)
            .unwrap_or_else(|| open.doc.cursor().line);
        lines.push(primary);
        for selection in &open.extra_selections {
            let line = selection.normalized().0.line;
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
        for pos in &open.extra_cursors {
            if !lines.contains(&pos.line) {
                lines.push(pos.line);
            }
        }
        lines
    }

    /// Move cursors/selections out of newly hidden lines to the end of the
    /// folded range's start line, matching VS Code's hidden-range adjustment.
    fn adjust_cursor_out_of_folds(&mut self, idx: usize) {
        let Some(open) = self.docs.get_mut(idx) else { return };
        if open.folds.is_empty() {
            return;
        }
        let OpenDoc {
            doc,
            folds,
            fold_ranges,
            extra_cursors,
            extra_selections,
            ..
        } = open;
        let hidden_target = |line: usize| -> Option<Position> {
            let mut current = line;
            for _ in 0..=fold_ranges.len() {
                let mut next: Option<usize> = None;
                for &(s, e) in fold_ranges.iter() {
                    if e > s && folds.contains(&s) && s < current && current <= e {
                        next = Some(match next {
                            Some(prev) => prev.min(s),
                            None => s,
                        });
                    }
                }
                match next {
                    Some(s) if s != current => current = s,
                    _ => break,
                }
            }
            (current != line).then(|| Position::new(current, doc.line_len(current)))
        };
        let selection = doc.selection;
        let new_anchor = hidden_target(selection.anchor.line).unwrap_or(selection.anchor);
        let new_cursor = hidden_target(selection.cursor.line).unwrap_or(selection.cursor);
        let new_extras: Vec<Position> = extra_cursors
            .iter()
            .map(|p| hidden_target(p.line).unwrap_or(*p))
            .collect();
        let new_extra_selections: Vec<Selection> = extra_selections
            .iter()
            .map(|s| {
                Selection::between(
                    hidden_target(s.anchor.line).unwrap_or(s.anchor),
                    hidden_target(s.cursor.line).unwrap_or(s.cursor),
                )
            })
            .collect();
        if new_anchor != selection.anchor || new_cursor != selection.cursor {
            doc.set_selection(new_anchor, new_cursor);
        }
        *extra_cursors = new_extras;
        *extra_selections = new_extra_selections;
    }

    fn finish_fold_change(&mut self, idx: usize) {
        self.adjust_cursor_out_of_folds(idx);
        self.docs[idx].wrap_key = None;
        self.refresh_active_wrap();
        self.ensure_cursor_visible();
        self.clamp_scroll();
    }

    /// Fold or unfold the innermost fold range containing `line` (if any).
    pub fn toggle_fold_at(&mut self, line: usize) {
        let Some((idx, regions)) = self.active_fold_regions() else { return };
        let Some(region) = innermost_fold_at(&regions, line) else {
            self.status_message = Some("No foldable range on this line".into());
            return;
        };
        if !self.docs[idx].folds.remove(&region.start) {
            self.docs[idx].folds.insert(region.start);
        }
        self.finish_fold_change(idx);
    }

    /// Jump the active editor cursor to the matching bracket.
    pub fn jump_to_bracket(&mut self) {
        let moved = self
            .active_doc_mut()
            .is_some_and(|open| open.doc.jump_to_bracket());
        if moved {
            self.ensure_cursor_visible();
        }
    }

    /// Select the active editor's matching bracket pair.
    pub fn select_to_bracket(&mut self) {
        let selected = self
            .active_doc_mut()
            .is_some_and(|open| open.doc.select_to_bracket());
        if selected {
            self.ensure_cursor_visible();
        }
    }

    pub fn toggle_fold_at_cursor(&mut self) {
        let lines = self.fold_selection_lines();
        let Some((idx, regions)) = self.active_fold_regions() else { return };
        let mut starts = Vec::new();
        for &line in &lines {
            if let Some(region) = innermost_fold_at(&regions, line) {
                if !starts.contains(&region.start) {
                    starts.push(region.start);
                }
            }
        }
        if starts.is_empty() {
            self.status_message = Some("No foldable range on this line".into());
            return;
        }
        for start in starts {
            if !self.docs[idx].folds.remove(&start) {
                self.docs[idx].folds.insert(start);
            }
        }
        self.finish_fold_change(idx);
    }

    fn fold_primary_line(&self) -> Option<usize> {
        let open = self.active_doc()?;
        Some(
            open.doc
                .selected_range()
                .map(|(start, _)| start.line)
                .unwrap_or_else(|| open.doc.cursor().line),
        )
    }

    fn goto_fold_target(&mut self, target: Option<usize>) {
        let Some(line) = target else { return };
        if let Some(open) = self.active_doc_mut() {
            open.clear_multi_cursors();
            open.doc.set_cursor(Position::new(line, 0), false);
        }
        self.ensure_cursor_visible();
        self.clamp_scroll();
    }

    pub fn goto_parent_fold(&mut self) {
        let line = self.fold_primary_line();
        let Some((_, regions)) = self.active_fold_regions() else { return };
        let target = line.and_then(|line| parent_fold_line(&regions, line));
        self.goto_fold_target(target);
    }

    pub fn goto_previous_fold(&mut self) {
        let line = self.fold_primary_line();
        let Some((_, regions)) = self.active_fold_regions() else { return };
        let target = line.and_then(|line| previous_fold_line(&regions, line));
        self.goto_fold_target(target);
    }

    pub fn goto_next_fold(&mut self) {
        let line = self.fold_primary_line();
        let Some((_, regions)) = self.active_fold_regions() else { return };
        let target = line.and_then(|line| next_fold_line(&regions, line));
        self.goto_fold_target(target);
    }

    /// Create collapsed user-defined fold ranges from non-empty selections.
    /// A selection ending at column 0 excludes that trailing line, matching
    /// VS Code's Create Folding Range from Selection.
    pub fn create_manual_fold_from_selection(&mut self) {
        let Some(idx) = self.active else { return };
        let mut selections: Vec<Selection> = Vec::new();
        {
            let Some(open) = self.docs.get(idx) else { return };
            let primary = open.doc.selection;
            if !primary.is_empty() {
                selections.push(primary);
            }
            for selection in &open.extra_selections {
                if !selection.is_empty() {
                    selections.push(*selection);
                }
            }
        }
        if selections.is_empty() {
            return;
        }
        let mut added: Vec<(usize, usize)> = Vec::new();
        let mut collapsed_starts: Vec<Position> = Vec::new();
        for selection in selections {
            let (start, end) = selection.normalized();
            let mut end_line = end.line;
            if end.col == 0 && end_line > start.line {
                end_line -= 1;
            }
            if end_line > start.line {
                added.push((start.line, end_line));
                collapsed_starts.push(Position::new(start.line, 0));
            }
        }
        if added.is_empty() {
            return;
        }
        added.sort_unstable();
        let open = &mut self.docs[idx];
        for (start, end) in added {
            if let Some(existing) = open.manual_fold_ranges.iter_mut().find(|r| r.0 == start) {
                existing.1 = existing.1.max(end);
            } else if !open.manual_fold_ranges.iter().any(|r| r.0 == start) {
                open.manual_fold_ranges.push((start, end));
            }
            open.folds.insert(start);
        }
        open.manual_fold_ranges.sort_unstable();
        // Collapse each originating selection to the start of its new range.
        let primary_start = collapsed_starts[0];
        if !collapsed_starts.is_empty() {
            open.doc.set_selection(primary_start, primary_start);
            open.extra_selections.clear();
            open.extra_cursors.retain(|p| *p != primary_start);
        }
        open.fold_ranges_version = None;
        open.wrap_key = None;
        self.finish_fold_change(idx);
    }

    /// Remove manual folding ranges: empty selections target the containing
    /// manual range (or all manual ranges when none contains the cursor),
    /// while non-empty selections remove intersecting manual ranges.
    pub fn remove_manual_folding_ranges(&mut self) {
        let Some(idx) = self.active else { return };
        let mut selections: Vec<Selection> = Vec::new();
        {
            let Some(open) = self.docs.get(idx) else { return };
            selections.push(open.doc.selection);
            selections.extend(open.extra_selections.iter().copied());
        }
        let open = &mut self.docs[idx];
        if open.manual_fold_ranges.is_empty() {
            return;
        }
        let mut remove_all = false;
        let mut remove_ranges: Vec<(usize, usize)> = Vec::new();
        for selection in selections {
            let (start, end) = selection.normalized();
            if start == end {
                let line = start.line;
                if let Some(range) = open
                    .manual_fold_ranges
                    .iter()
                    .filter(|(s, e)| *s <= line && line <= *e)
                    .min_by_key(|(s, e)| e.saturating_sub(*s))
                {
                    if !remove_ranges.contains(range) {
                        remove_ranges.push(*range);
                    }
                } else {
                    remove_all = true;
                }
            } else {
                let mut end_line = end.line;
                if end.col == 0 && end_line > start.line {
                    end_line -= 1;
                }
                for range in &open.manual_fold_ranges {
                    if range.0 <= end_line && start.line <= range.1 {
                        if !remove_ranges.contains(range) {
                            remove_ranges.push(*range);
                        }
                    }
                }
            }
        }
        let before = open.manual_fold_ranges.len();
        let removed_ranges: Vec<(usize, usize)> = if remove_all {
            open.manual_fold_ranges.clone()
        } else {
            remove_ranges
        };
        if remove_all {
            open.manual_fold_ranges.clear();
        } else {
            open.manual_fold_ranges
                .retain(|range| !removed_ranges.contains(range));
        }
        if open.manual_fold_ranges.len() == before {
            return;
        }
        for range in &removed_ranges {
            open.folds.remove(&range.0);
        }
        open.fold_ranges_version = None;
        open.wrap_key = None;
        self.finish_fold_change(idx);
    }

    fn fold_range_starts(&mut self, ranges: &[(usize, usize)], collapse: bool) {
        let Some(idx) = self.active else { return };
        let mut changed = false;
        for &(start, end) in ranges {
            if end <= start {
                continue;
            }
            let exists = self.docs[idx]
                .fold_ranges
                .binary_search_by_key(&start, |r| r.0)
                .is_ok_and(|i| self.docs[idx].fold_ranges[i].1 >= end);
            if !exists {
                continue;
            }
            if collapse {
                changed |= self.docs[idx].folds.insert(start);
            } else {
                changed |= self.docs[idx].folds.remove(&start);
            }
        }
        if changed {
            self.finish_fold_change(idx);
        }
    }

    fn set_marker_regions_collapsed(&mut self, collapse: bool) {
        let Some(idx) = self.active else { return };
        self.refresh_active_wrap();
        let ranges = crate::model::viewmap::region_fold_ranges(&self.docs[idx].doc);
        self.fold_range_starts(&ranges, collapse);
    }

    /// Fold every `#region` / `// region` / `#pragma region` marker range.
    pub fn fold_all_marker_regions(&mut self) {
        self.set_marker_regions_collapsed(true);
    }

    /// Unfold every region-marker fold range.
    pub fn unfold_all_marker_regions(&mut self) {
        self.set_marker_regions_collapsed(false);
    }

    /// Fold every multi-line block comment range.
    pub fn fold_all_block_comments(&mut self) {
        let Some(idx) = self.active else { return };
        self.refresh_active_wrap();
        let ranges = crate::model::viewmap::block_comment_fold_ranges(&self.docs[idx].doc);
        self.fold_range_starts(&ranges, true);
    }

    /// Toggle folding for the leading import block.
    pub fn toggle_import_fold(&mut self) {
        let Some(idx) = self.active else { return };
        self.refresh_active_wrap();
        let ranges = crate::model::viewmap::import_fold_ranges(&self.docs[idx].doc);
        let mut changed = false;
        for (start, end) in ranges {
            if end <= start {
                continue;
            }
            let exists = self.docs[idx]
                .fold_ranges
                .binary_search_by_key(&start, |r| r.0)
                .is_ok_and(|i| self.docs[idx].fold_ranges[i].1 >= end);
            if !exists {
                continue;
            }
            if !self.docs[idx].folds.remove(&start) {
                changed |= self.docs[idx].folds.insert(start);
            } else {
                changed = true;
            }
        }
        if changed {
            self.finish_fold_change(idx);
        }
    }

    /// Fold the innermost range at each cursor, or its nearest expanded parent
    /// when that range is already collapsed.
    pub fn fold_at_cursor(&mut self) {
        let lines = self.fold_selection_lines();
        let Some((idx, regions)) = self.active_fold_regions() else { return };
        let mut changed = false;
        for &line in &lines {
            let target = regions.iter().rev().find(|r| {
                r.start <= line && line <= r.end && !self.docs[idx].folds.contains(&r.start)
            });
            if let Some(region) = target {
                changed |= self.docs[idx].folds.insert(region.start);
            }
        }
        if changed {
            self.finish_fold_change(idx);
        }
    }

    /// Unfold the innermost range at each cursor if it is collapsed.
    pub fn unfold_at_cursor(&mut self) {
        let lines = self.fold_selection_lines();
        let Some((idx, regions)) = self.active_fold_regions() else { return };
        let mut changed = false;
        for &line in &lines {
            if let Some(region) = innermost_fold_at(&regions, line) {
                changed |= self.docs[idx].folds.remove(&region.start);
            }
        }
        if changed {
            self.finish_fold_change(idx);
        }
    }

    /// Collapse (or expand) the range at each cursor and all nested ranges.
    fn set_collapse_recursively(&mut self, lines: &[usize], collapse: bool) {
        let Some((idx, regions)) = self.active_fold_regions() else { return };
        let mut targets = Vec::new();
        for &line in lines {
            let Some(region) = innermost_fold_at(&regions, line) else {
                continue;
            };
            for r in &regions {
                if region.start <= r.start && r.end <= region.end && !targets.contains(&r.start) {
                    targets.push(r.start);
                }
            }
        }
        let mut changed = false;
        for start in targets {
            if collapse {
                changed |= self.docs[idx].folds.insert(start);
            } else {
                changed |= self.docs[idx].folds.remove(&start);
            }
        }
        if changed {
            self.finish_fold_change(idx);
        }
    }

    pub fn fold_recursively_at_cursor(&mut self) {
        let lines = self.fold_selection_lines();
        self.set_collapse_recursively(&lines, true);
    }

    pub fn unfold_recursively_at_cursor(&mut self) {
        let lines = self.fold_selection_lines();
        self.set_collapse_recursively(&lines, false);
    }

    /// Toggle the range at each cursor and set its whole subtree to the new
    /// state, matching VS Code's Toggle Fold Recursively.
    pub fn toggle_fold_recursively_at_cursor(&mut self) {
        let lines = self.fold_selection_lines();
        let Some((idx, regions)) = self.active_fold_regions() else { return };
        let mut targets: Vec<(usize, bool)> = Vec::new();
        for &line in &lines {
            let Some(region) = innermost_fold_at(&regions, line) else {
                continue;
            };
            let collapse = !self.docs[idx].folds.contains(&region.start);
            for r in &regions {
                if region.start <= r.start && r.end <= region.end {
                    if let Some((_, desired)) = targets.iter_mut().find(|(start, _)| *start == r.start) {
                        *desired = collapse;
                    } else {
                        targets.push((r.start, collapse));
                    }
                }
            }
        }
        let mut changed = false;
        for (start, collapse) in targets {
            if collapse {
                changed |= self.docs[idx].folds.insert(start);
            } else {
                changed |= self.docs[idx].folds.remove(&start);
            }
        }
        if changed {
            self.finish_fold_change(idx);
        }
    }

    /// Collapse or expand every range not nested with the cursor's range.
    fn set_collapse_for_rest(&mut self, lines: &[usize], collapse: bool) {
        let Some((idx, regions)) = self.active_fold_regions() else { return };
        let mut blocked = Vec::new();
        for &line in lines {
            if let Some(region) = innermost_fold_at(&regions, line) {
                if !blocked.iter().any(|b: &FoldRegion| b.start == region.start) {
                    blocked.push(region);
                }
            }
        }
        let mut targets = Vec::new();
        for r in &regions {
            let related = blocked.iter().any(|b| {
                (b.start <= r.start && r.end <= b.end) || (r.start <= b.start && b.end <= r.end)
            });
            if !related {
                targets.push(r.start);
            }
        }
        let mut changed = false;
        for start in targets {
            if collapse {
                changed |= self.docs[idx].folds.insert(start);
            } else {
                changed |= self.docs[idx].folds.remove(&start);
            }
        }
        if changed {
            self.finish_fold_change(idx);
        }
    }

    pub fn fold_all_except_cursor(&mut self) {
        let lines = self.fold_selection_lines();
        self.set_collapse_for_rest(&lines, true);
    }

    pub fn unfold_all_except_cursor(&mut self) {
        let lines = self.fold_selection_lines();
        self.set_collapse_for_rest(&lines, false);
    }

    /// Fold all ranges at nesting depth `level`, skipping ranges that contain
    /// a cursor/selection line.
    pub fn fold_level(&mut self, level: usize) {
        if !(1..=7).contains(&level) {
            return;
        }
        let lines = self.fold_selection_lines();
        let Some((idx, regions)) = self.active_fold_regions() else { return };
        let mut targets = Vec::new();
        for r in &regions {
            if r.level == level
                && !self.docs[idx].folds.contains(&r.start)
                && !lines.iter().any(|&line| r.start <= line && line <= r.end)
            {
                targets.push(r.start);
            }
        }
        let mut changed = false;
        for start in targets {
            changed |= self.docs[idx].folds.insert(start);
        }
        if changed {
            self.finish_fold_change(idx);
        }
    }

    pub fn fold_all(&mut self) {
        self.refresh_active_wrap();
        let Some(idx) = self.active else { return };
        if self.docs[idx].doc.line_count() > crate::model::viewmap::MAX_WRAP_LINES {
            self.status_message = Some("Folding is disabled for files over 50k lines".into());
            return;
        }
        let ranges = self.docs[idx].fold_ranges.clone();
        let before = self.docs[idx].folds.len();
        for (s, e) in ranges {
            if e > s {
                self.docs[idx].folds.insert(s);
            }
        }
        let added = self.docs[idx].folds.len().saturating_sub(before);
        self.finish_fold_change(idx);
        self.status_message = Some(format!("Folded {added} region(s)"));
    }

    pub fn unfold_all(&mut self) {
        self.refresh_active_wrap();
        let Some(idx) = self.active else { return };
        let removed = self.docs[idx].folds.len();
        self.docs[idx].folds.clear();
        self.finish_fold_change(idx);
        self.status_message = Some(format!("Unfolded {removed} region(s)"));
    }

    /// Add an extra cursor at `pos` (Alt+Click). The primary cursor stays put;
    /// any primary selection is collapsed so all cursors are insertion points.
    pub fn add_extra_cursor_at(&mut self, pos: Position) {
        let Some(open) = self.active_doc_mut() else { return };
        let primary = open.doc.cursor();
        open.doc.set_cursor(primary, false);
        if pos != primary && !open.extra_cursors.contains(&pos) {
            open.extra_cursors.push(pos);
        }
        self.ensure_cursor_visible();
    }

    /// Number of visible display rows in the active document (wrapped rows
    /// when word wrap is active, otherwise logical lines).
    pub fn active_row_count(&self) -> usize {
        let Some(open) = self.active_doc() else {
            return 0;
        };
        if open.wrap_key.is_some() {
            open.wrap
                .as_ref()
                .map(|w| w.row_count())
                .unwrap_or(open.doc.line_count())
        } else {
            open.doc.line_count()
        }
    }

    /// Logical line displayed at display row `row`.
    pub fn line_for_row(&self, row: usize) -> usize {
        let Some(open) = self.active_doc() else {
            return 0;
        };
        if open.wrap_key.is_some() {
            if let Some(w) = &open.wrap {
                if let Some(info) = w.row(row) {
                    return info.line;
                }
            }
        }
        row.min(open.doc.line_count().saturating_sub(1))
    }

    /// Pixel position in the active document from window coordinates.
    pub fn position_from_point(
        &self,
        wx: f32,
        wy: f32,
    ) -> Option<crate::model::document::Position> {
        use crate::model::document::Position;
        let idx = self.active?;
        let open = self.docs.get(idx)?;
        let rel_x = wx - self.geom.vp_x;
        let rel_y = wy - self.geom.vp_y;
        let raw_row = ((rel_y + open.scroll_y) / LINE_H).floor();
        let text_x = rel_x - (self.gutter_w + TEXT_PAD) + open.scroll_x;
        let target_disp = (text_x / self.char_w).floor().max(0.0) as usize;
        if let Some(wrap) = &open.wrap {
            if open.wrap_key.as_ref().map(|k| k.0) == Some(open.doc.version) && wrap.row_count() > 0 {
                let row = raw_row.clamp(0.0, (wrap.row_count() - 1) as f32) as usize;
                if let Some(pos) = wrap.position_at(&open.doc, row, target_disp) {
                    return Some(pos);
                }
            }
        }
        let line_count = open.doc.line_count();
        let line = raw_row.clamp(0.0, (line_count.saturating_sub(1)) as f32) as usize;
        let line_str = open.doc.line(line);
        let col = raw_col_for_display(&line_str, target_disp);
        Some(Position::new(line, col))
    }

    pub fn ensure_cursor_visible(&mut self) {
        self.refresh_active_wrap();
        let char_w = self.char_w;
        let gutter = self.gutter_w;
        let (_, _, vp_w, vp_h) = self.editor_viewport();
        if let Some(open) = self.active_doc_mut() {
            let cursor = open.doc.cursor();
            let row_idx = open
                .wrap
                .as_ref()
                .and_then(|w| w.row_of_position(cursor.line, cursor.col))
                .map(|(r, _)| r)
                .unwrap_or(cursor.line);
            let wrapped = open
                .wrap
                .as_ref()
                .map(|w| w.wrap_cols != usize::MAX)
                .unwrap_or(false);
            let y = row_idx as f32 * LINE_H;
            let vh = vp_h.max(LINE_H);
            if y < open.scroll_y {
                open.scroll_y = y;
            } else if y + LINE_H > open.scroll_y + vh - 2.0 {
                open.scroll_y = y + LINE_H - vh + 2.0;
            }
            open.scroll_y = open.scroll_y.max(0.0);
            let text_w = (vp_w - gutter - TEXT_PAD - 14.0).max(40.0);
            let disp = display_col(&open.doc.line(cursor.line), cursor.col);
            if disp > open.max_line_cols {
                open.max_line_cols = disp;
            }
            if wrapped {
                open.scroll_x = 0.0;
            } else {
                let x = disp as f32 * char_w;
                if x < open.scroll_x + 4.0 {
                    open.scroll_x = (x - 24.0).max(0.0);
                } else if x + char_w * 1.5 > open.scroll_x + text_w {
                    open.scroll_x = x + char_w * 1.5 - text_w;
                }
                open.scroll_x = open.scroll_x.max(0.0);
            }
        }
        self.schedule_session_save();
    }

    /// Clamp scroll offsets to the document dimensions.
    pub fn clamp_scroll(&mut self) {
        self.refresh_active_wrap();
        let (_, _, vp_w, vp_h) = self.editor_viewport();
        let char_w = self.char_w;
        let gutter = self.gutter_w;
        if let Some(open) = self.active_doc_mut() {
            let row_count = open
                .wrap
                .as_ref()
                .map(|w| w.row_count())
                .unwrap_or_else(|| open.doc.line_count());
            let wrapped = open
                .wrap
                .as_ref()
                .map(|w| w.wrap_cols != usize::MAX)
                .unwrap_or(false);
            let content_h = row_count as f32 * LINE_H + 8.0;
            let max_y = (content_h - vp_h).max(0.0);
            open.scroll_y = open.scroll_y.clamp(0.0, max_y);
            if wrapped {
                open.scroll_x = 0.0;
            } else {
                let content_w = open.max_line_cols as f32 * char_w + TEXT_PAD * 2.0 + 40.0;
                let visible_w = (vp_w - gutter - 14.0).max(40.0);
                let max_x = (content_w - visible_w).max(0.0);
                open.scroll_x = open.scroll_x.clamp(0.0, max_x);
            }
        }
    }

    fn scroll_editor(&mut self, delta_lines: f32, delta_cols: f32) {
        let char_w = self.char_w;
        if let Some(open) = self.active_doc_mut() {
            open.scroll_y -= delta_lines * LINE_H * 3.0;
            open.scroll_x -= delta_cols * char_w * 3.0;
        }
        self.clamp_scroll();
    }

    // ---- view helpers -----------------------------------------------------

    pub fn rel_path(&self, path: &Path) -> String {
        path.strip_prefix(self.workspace.root.as_deref().unwrap_or(Path::new("/")))
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| path.display().to_string())
    }

    /// Copy the focused Explorer selection (or active file) path to the
    /// clipboard, mirroring VS Code's Copy Path and Copy Relative Path.
    fn copy_resource_path(&mut self, relative: bool, window: &mut Window) {
        let Some(path) = self.explorer_target_path() else {
            return;
        };
        let text = if relative {
            self.workspace
                .root
                .as_ref()
                .and_then(|root| path.strip_prefix(root).ok())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| path.display().to_string())
        } else {
            path.display().to_string()
        };
        window.write_clipboard(&text);
    }

    pub fn language_of(&self, path: &Path) -> Language {
        Language::from_path(path)
    }

    pub fn title_text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(panel) = self
            .active_webview
            .as_ref()
            .and_then(|id| self.ext_webviews.get(id))
        {
            parts.push(panel.title.clone());
        } else if let Some(idx) = self.active {
            let name = self.doc_display_name(idx);
            let dirty = if self.docs[idx].doc.dirty { "● " } else { "" };
            parts.push(format!("{dirty}{name}"));
        }
        if self.workspace.root.is_some() {
            parts.push(self.workspace.root_name.clone());
        }
        parts.push("bucode".to_string());
        parts.join(" — ")
    }

    fn title_cache_matches(&self) -> bool {
        let cache = &self.title_cache;
        if cache.title.is_empty() {
            return false;
        }
        let panel = self
            .active_webview
            .as_ref()
            .and_then(|id| self.ext_webviews.get(id));
        let (webview_id, webview_title) = match panel {
            Some(panel) => (Some(panel.id.as_str()), panel.title.as_str()),
            None => (None, ""),
        };
        if cache.webview_id.as_deref() != webview_id || cache.webview_title != webview_title {
            return false;
        }
        if cache.active != self.active {
            return false;
        }
        let open = self.active.and_then(|idx| self.docs.get(idx));
        let doc_path = open.and_then(|o| o.doc.path.as_deref());
        if cache.doc_path.as_deref() != doc_path {
            return false;
        }
        let untitled = open.and_then(|o| {
            if o.doc.path.is_none() {
                o.untitled.as_deref()
            } else {
                None
            }
        });
        if cache.untitled.as_deref() != untitled {
            return false;
        }
        if cache.dirty != open.is_some_and(|o| o.doc.dirty) {
            return false;
        }
        let root_present = self.workspace.root.is_some();
        if cache.root_present != root_present {
            return false;
        }
        if root_present && cache.root_name != self.workspace.root_name {
            return false;
        }
        true
    }

    fn refresh_window_title(&mut self) {
        if self.title_cache_matches() {
            return;
        }
        let title = self.title_text();
        let panel = self
            .active_webview
            .as_ref()
            .and_then(|id| self.ext_webviews.get(id));
        let (webview_id, webview_title) = match panel {
            Some(panel) => (Some(panel.id.clone()), panel.title.clone()),
            None => (None, String::new()),
        };
        let open = self.active.and_then(|idx| self.docs.get(idx));
        self.title_cache = WindowTitleCache {
            title,
            webview_id,
            webview_title,
            active: self.active,
            doc_path: open.and_then(|o| o.doc.path.clone()),
            untitled: open.and_then(|o| {
                if o.doc.path.is_none() {
                    o.untitled.clone()
                } else {
                    None
                }
            }),
            dirty: open.is_some_and(|o| o.doc.dirty),
            root_present: self.workspace.root.is_some(),
            root_name: self.workspace.root_name.clone(),
        };
    }

    // ---- settings / keymap -------------------------------------------------

    /// Resolve VS Code's debug context keys from the active debug session.
    /// A selected compound child takes precedence while it is active; when it
    /// is not, fall back to the active primary session and then any active
    /// compound child.
    fn debug_context_keys(&self) -> (bool, DebugContextState, Option<String>) {
        let active_status = |status: DebugStatus| {
            matches!(
                status,
                DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
            )
        };
        if !self.debug.is_active() {
            return (false, DebugContextState::Inactive, None);
        }
        let selected = self
            .debug
            .selected_session
            .and_then(|index| self.debug.compound_children.get(index))
            .filter(|child| active_status(child.status));
        let (status, debug_type) = if let Some(child) = selected {
            (child.status, Some(child.kind.as_str()))
        } else if active_status(self.debug.status) {
            (
                self.debug.status,
                self.debug.session_type.as_deref().or_else(|| {
                    self.debug
                        .active_config
                        .as_ref()
                        .map(|config| config.kind.as_str())
                }),
            )
        } else if let Some(child) = self
            .debug
            .compound_children
            .iter()
            .find(|child| active_status(child.status))
        {
            (child.status, Some(child.kind.as_str()))
        } else {
            return (false, DebugContextState::Inactive, None);
        };
        let state = match status {
            DebugStatus::Starting => DebugContextState::Initializing,
            DebugStatus::Running => DebugContextState::Running,
            DebugStatus::Paused => DebugContextState::Stopped,
            DebugStatus::Idle | DebugStatus::Terminated => DebugContextState::Inactive,
        };
        let debug_type = debug_type
            .filter(|kind| !kind.is_empty())
            .map(str::to_string);
        (true, state, debug_type)
    }

    pub fn key_context(&self) -> KeyContext {
        let focus = self.focus;
        let active = self.active_doc();
        let (
            has_selection,
            has_multiple_selections,
            editor_is_open,
            resource_is_dirty,
            active_editor_is_pinned,
            active_editor_is_preview,
            language,
            path,
        ) = match active {
            Some(open) => (
                open.doc.selected_range().is_some(),
                open.has_multi_cursor(),
                true,
                open.doc.dirty,
                open.pinned,
                open.preview,
                open.doc
                    .language
                    .lsp_id()
                    .unwrap_or("plaintext")
                    .to_string(),
                open.doc.path.clone(),
            ),
            None => (
                false,
                false,
                false,
                false,
                false,
                false,
                "plaintext".to_string(),
                None,
            ),
        };
        let resource_is_untitled = editor_is_open && path.is_none();
        let (scheme, filename, extname, dirname, path_str) = match path {
            Some(path) => {
                let filename = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let extname = path
                    .extension()
                    .map(|e| format!(".{}", e.to_string_lossy()))
                    .unwrap_or_default();
                let dirname = path
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                (
                    "file".to_string(),
                    filename,
                    extname,
                    dirname,
                    path.display().to_string(),
                )
            }
            None => {
                let name = self
                    .active
                    .and_then(|i| self.docs.get(i))
                    .and_then(|open| open.untitled.clone())
                    .unwrap_or_else(|| "Untitled".to_string());
                (
                    "untitled".to_string(),
                    name,
                    String::new(),
                    String::new(),
                    String::new(),
                )
            }
        };
        let input_focus = matches!(
            focus,
            FocusArea::Input
                | FocusArea::Find
                | FocusArea::Search
                | FocusArea::ExtensionsSearch
                | FocusArea::InlineChat
                | FocusArea::ScmInput
        );
        let mut extra = self.ext_context_keys.clone();
        extra.insert(
            "workspaceFolderCount".to_string(),
            serde_json::json!(if self.workspace.root.is_some() { 1 } else { 0 }),
        );
        extra.insert("isWeb".to_string(), serde_json::json!(false));
        extra.insert("isWorkspaceTrusted".to_string(), serde_json::json!(true));
        extra.insert("isSessionsWindow".to_string(), serde_json::json!(false));
        extra.insert("isLinux".to_string(), serde_json::json!(true));
        extra.insert("isWindows".to_string(), serde_json::json!(false));
        extra.insert("isMacintosh".to_string(), serde_json::json!(false));
        extra.insert("isMac".to_string(), serde_json::json!(false));
        extra.insert("isRemote".to_string(), serde_json::json!(false));
        extra.insert(
            "fileCopied".to_string(),
            serde_json::json!(
                self.explorer_clipboard
                    .as_ref()
                    .is_some_and(|clipboard| !clipboard.paths.is_empty())
            ),
        );
        extra.insert(
            "explorerResourceCut".to_string(),
            serde_json::json!(
                self.explorer_clipboard.as_ref().is_some_and(|clipboard| {
                    clipboard.cut
                        && self.workspace.selected.as_ref().is_some_and(|selected| {
                            clipboard
                                .paths
                                .iter()
                                .any(|path| path == selected || match (path.canonicalize(), selected.canonicalize()) {
                                    (Ok(a), Ok(b)) => a == b,
                                    _ => false,
                                })
                        })
                })
            ),
        );
        if let Some(session_type) = self.debug.session_type.as_deref() {
            extra.insert(
                "debugConfigurationType".to_string(),
                serde_json::json!(session_type),
            );
        }
        // `debugState`/`inDebugMode`/`debugType` resolve from typed KeyContext
        // fields below so compound sessions and the initializing state are
        // represented faithfully and extension `setContext` overrides still
        // take precedence in `KeyContext::lookup_opt`.
        let (in_debug_mode, debug_state, debug_type) = self.debug_context_keys();
        let sidebar_shown = self.sidebar_shown();
        let explorer_viewlet_visible = sidebar_shown && self.sidebar == SidebarView::Explorer;
        let search_viewlet_visible = sidebar_shown && self.sidebar == SidebarView::Search;
        let panel_visible = self.panel_shown();
        let terminal_is_open = panel_visible
            && self.panel_tab == PanelTab::Terminal
            && (self.terminal.is_some()
                || !self.ext_terminals.is_empty()
                || self.task_terminals.iter().any(|t| !t.closed));
        let (quick_input_visible, quick_pick_visible, input_box_visible, confirm_dialog_visible) =
            match &self.overlay {
                Overlay::Palette(state) => (
                    true,
                    state.mode == PaletteMode::QuickPick,
                    false,
                    false,
                ),
                Overlay::ExtPick(_) => (true, true, false, false),
                Overlay::Input(_) | Overlay::ExtInput(_) => (true, false, true, false),
                Overlay::Confirm(_) => (false, false, false, true),
                Overlay::None => (false, false, false, false),
            };
        let rename_input_visible = matches!(
            &self.overlay,
            Overlay::Input(InputState {
                purpose: InputPurpose::RenameSymbol | InputPurpose::RenameExplorerEntry,
                ..
            })
        );
        let replace_active = (self.find.open && self.find.replace_open)
            || (search_viewlet_visible && self.search_replace_open);
        let search_input_focus =
            focus == FocusArea::Search && self.search_field == SearchField::Query;
        let replace_input_focus = (focus == FocusArea::Find && self.find.focus_replace)
            || (focus == FocusArea::Search && self.search_field == SearchField::Replace);
        let debug_paused = in_debug_mode && self.debug.selected_is_paused();
        let active_editor = if self.settings_open {
            Some("workbench.editor.settings2")
        } else if self.keybindings_open {
            Some("workbench.editor.keybindings")
        } else if self.active_webview.is_some() {
            Some("WebviewEditor")
        } else if self.active.is_some() {
            Some("workbench.editors.files.textFileEditor")
        } else {
            None
        };
        let workbench_state = if self.workspace.root.is_some() {
            "folder"
        } else {
            "empty"
        };
        let active_editor_available_editor_ids = match self.active_editor_target() {
            Some((path, _)) => self.cached_available_editor_ids_for_path(&path),
            None => String::new(),
        };
        KeyContext {
            editor_text_focus: focus == FocusArea::Editor,
            editor_focus: matches!(focus, FocusArea::Editor | FocusArea::Find),
            find_input_focus: focus == FocusArea::Find,
            find_widget_visible: self.find.open,
            search_focus: focus == FocusArea::Search,
            search_input_focus,
            replace_input_focus,
            explorer_focus: focus == FocusArea::Explorer,
            explorer_viewlet_visible,
            search_viewlet_visible,
            sidebar_focus: matches!(
                focus,
                FocusArea::Explorer
                    | FocusArea::Search
                    | FocusArea::ExtensionsSearch
                    | FocusArea::ScmInput
            ),
            side_bar_visible: sidebar_shown,
            activity_bar_visible: self.activity_bar_shown(),
            status_bar_visible: self.status_bar_shown(),
            panel_visible,
            palette_focus: focus == FocusArea::Palette,
            terminal_focus: focus == FocusArea::Terminal,
            terminal_is_open,
            terminal_process_supported: true,
            panel_focus: matches!(focus, FocusArea::Terminal | FocusArea::DebugConsole | FocusArea::Chat),
            input_focus,
            text_input_focus: input_focus
                || matches!(
                    focus,
                    FocusArea::Editor | FocusArea::Palette | FocusArea::Keybindings
                ),
            quick_input_visible,
            quick_pick_visible,
            input_box_visible,
            confirm_dialog_visible,
            suggest_widget_visible: self.completion.is_some(),
            parameter_hints_visible: self.signature_help.is_some(),
            rename_input_visible,
            replace_active,
            has_selection,
            has_multiple_selections,
            editor_is_open,
            resource_is_untitled,
            resource_is_dirty,
            active_editor_is_pinned,
            active_editor_is_preview,
            active_editor_group_empty: self.active.is_none(),
            readonly: false,
            can_navigate_back: self.navigation.can_go_back(),
            can_navigate_forward: self.navigation.can_go_forward(),
            can_toggle_word_wrap: self
                .active
                .and_then(|idx| self.docs.get(idx))
                .is_some_and(|open| open.restore_token.is_none()),
            editor_word_wrap: self
                .active
                .is_some_and(|idx| self.doc_word_wrap(idx)),
            panel_maximized: self.panel_maximized,
            in_zen_mode: self.zen_mode,
            in_debug_mode,
            debug_state,
            debug_type,
            debug_paused,
            debug_console_focus: focus == FocusArea::DebugConsole,
            diff_editor_focus: focus == FocusArea::Diff,
            merge_editor_focus: focus == FocusArea::Merge,
            focused_view: self.resolve_focused_view(),
            active_editor,
            active_editor_available_editor_ids,
            workbench_state,
            resource_language: language,
            resource_scheme: scheme,
            resource_filename: filename,
            resource_extname: extname,
            resource_dirname: dirname,
            resource_path: path_str,
            extra,
        }
    }

    /// Resolve `focusedView` for the current focus area and sidebar/panel
    /// selection. Explicitly focused contributed views win only while their
    /// container is the one currently on screen; built-in viewlets fall back
    /// to their primary view ID.
    fn resolve_focused_view(&self) -> Option<String> {
        let explicit_in = |container: &str| {
            self.focused_view.as_deref().filter(|id| {
                !id.is_empty()
                    && self
                        .ext_views
                        .iter()
                        .any(|view| view.id == *id && view.container == container)
            })
        };
        let first_view_in = |container: &str| {
            self.ext_views
                .iter()
                .find(|view| {
                    view.container == container
                        && matches!(view.kind.as_str(), "tree" | "webview")
                })
                .map(|view| view.id.clone())
        };
        if self.focus == FocusArea::ScmInput {
            return (self.sidebar_visible && self.sidebar == SidebarView::SourceControl)
                .then(|| "workbench.scm".to_string());
        }
        let sidebar_view_focus = matches!(
            self.focus,
            FocusArea::Explorer | FocusArea::Search | FocusArea::ExtensionsSearch
        );
        if sidebar_view_focus && self.sidebar_visible {
            let container = match self.sidebar {
                SidebarView::Explorer => Some("explorer"),
                SidebarView::SourceControl => Some("scm"),
                SidebarView::Run => Some("debug"),
                SidebarView::ExtensionView => Some(self.ext_sidebar_container.as_str()),
                _ => None,
            };
            if let Some(container) = container {
                if let Some(id) = explicit_in(container) {
                    return Some(id.to_string());
                }
                if let Some(id) = first_view_in(container) {
                    if self.sidebar == SidebarView::ExtensionView {
                        return Some(id);
                    }
                }
            }
            return match self.sidebar {
                SidebarView::Explorer => Some("workbench.explorer.fileView".to_string()),
                SidebarView::Search => Some("workbench.search".to_string()),
                SidebarView::SourceControl => Some("workbench.scm".to_string()),
                SidebarView::Run => Some("workbench.debug.welcome".to_string()),
                SidebarView::Extensions => Some("workbench.extensions.search".to_string()),
                SidebarView::ExtensionView => None,
                _ => None,
            };
        }
        if self.focus == FocusArea::Chat && self.chat_sidebar_visible {
            if let Some(container) = self.ext_secondary_container.as_deref() {
                if let Some(id) = explicit_in(container) {
                    return Some(id.to_string());
                }
                if let Some(id) = first_view_in(container) {
                    return Some(id);
                }
            }
        }
        None
    }

    /// Context used for menu items attached to a concrete Explorer resource.
    pub(crate) fn key_context_for_path(&self, path: &Path, is_dir: bool) -> KeyContext {
        let mut ctx = self.key_context();
        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let extname = path
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy()))
            .unwrap_or_default();
        let dirname = path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        ctx.explorer_focus = true;
        ctx.explorer_viewlet_visible = true;
        ctx.sidebar_focus = true;
        ctx.editor_focus = false;
        ctx.editor_text_focus = false;
        ctx.resource_scheme = "file".to_string();
        ctx.resource_filename = filename;
        ctx.resource_extname = extname;
        ctx.resource_dirname = dirname;
        ctx.resource_path = path.display().to_string();
        ctx.resource_language = if is_dir {
            String::new()
        } else {
            Language::from_path(path)
                .lsp_id()
                .unwrap_or("plaintext")
                .to_string()
        };
        ctx.extra.insert(
            "explorerResourceIsFolder".to_string(),
            serde_json::Value::Bool(is_dir),
        );
        let is_root = self
            .workspace
            .root
            .as_deref()
            .is_some_and(|root| root == path);
        ctx.extra.insert(
            "explorerResourceIsRoot".to_string(),
            serde_json::Value::Bool(is_root),
        );
        ctx.extra.insert(
            "explorerRootContext".to_string(),
            serde_json::Value::Bool(is_root),
        );
        ctx.extra.insert(
            "explorerResourceWritable".to_string(),
            serde_json::Value::Bool(true),
        );
        ctx.extra.insert(
            "explorerResourceCut".to_string(),
            serde_json::Value::Bool(
                self.explorer_clipboard.as_ref().is_some_and(|clipboard| {
                    clipboard.cut
                        && clipboard.paths.iter().any(|clip_path| {
                            clip_path == path
                                || match (clip_path.canonicalize(), path.canonicalize()) {
                                    (Ok(a), Ok(b)) => a == b,
                                    _ => false,
                                }
                        })
                }),
            ),
        );
        ctx
    }

    /// Context keys for a tab context menu, including resource metadata for
    /// the right-clicked document.
    pub(crate) fn key_context_for_editor_tab(&self, doc: usize) -> KeyContext {
        let mut ctx = self.key_context();
        ctx.editor_focus = true;
        ctx.editor_text_focus = false;
        ctx.has_selection = false;
        let Some(open) = self.docs.get(doc) else {
            return ctx;
        };
        let (scheme, filename, extname, dirname, path_str) = match open.doc.path.as_deref() {
            Some(path) => {
                let filename = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let extname = path
                    .extension()
                    .map(|e| format!(".{}", e.to_string_lossy()))
                    .unwrap_or_default();
                let dirname = path
                    .parent()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                (
                    "file".to_string(),
                    filename,
                    extname,
                    dirname,
                    path.display().to_string(),
                )
            }
            None => {
                let name = open
                    .untitled
                    .clone()
                    .unwrap_or_else(|| open.doc.name());
                ("untitled".to_string(), name, String::new(), String::new(), String::new())
            }
        };
        ctx.resource_scheme = scheme;
        ctx.resource_filename = filename;
        ctx.resource_extname = extname;
        ctx.resource_dirname = dirname;
        ctx.resource_path = path_str;
        ctx.resource_language = open
            .doc
            .language
            .lsp_id()
            .unwrap_or("plaintext")
            .to_string();
        ctx.resource_is_dirty = open.doc.dirty;
        ctx.active_editor_is_pinned = open.pinned;
        ctx.active_editor_is_preview = open.preview;
        ctx.active_editor_available_editor_ids = open
            .doc
            .path
            .as_deref()
            .map(|path| self.available_editor_ids_for_path(path))
            .unwrap_or_default();
        ctx
    }

    /// Context keys for an active webview panel or custom editor surface.
    /// `activeWebviewPanelId` is set for regular webviews (whose resource
    /// scheme is `webview-panel`); custom editors keep their backing file and
    /// set `activeCustomEditorId` instead.
    pub(crate) fn key_context_for_webview_panel(&self, panel: &ExtWebviewPanel) -> KeyContext {
        if let Some(path) = panel.resource_path.as_deref() {
            let mut ctx = self.key_context_for_path(path, false);
            ctx.explorer_focus = false;
            ctx.sidebar_focus = false;
            ctx.editor_focus = true;
            ctx.editor_text_focus = false;
            ctx.active_editor = Some("WebviewEditor");
            ctx.extra.insert(
                "activeCustomEditorId".to_string(),
                serde_json::json!(panel.view_type),
            );
            ctx.extra.insert(
                "resource".to_string(),
                serde_json::json!(format!("file://{}", path.display())),
            );
            ctx.active_editor_available_editor_ids =
                self.available_editor_ids_for_path(path);
            return ctx;
        }
        let mut ctx = self.key_context();
        ctx.editor_focus = true;
        ctx.editor_text_focus = false;
        ctx.has_selection = false;
        ctx.active_editor = Some("WebviewEditor");
        ctx.active_editor_available_editor_ids.clear();
        ctx.resource_scheme = "webview-panel".to_string();
        ctx.resource_filename.clear();
        ctx.resource_extname.clear();
        ctx.resource_dirname.clear();
        ctx.resource_path.clear();
        ctx.resource_language.clear();
        let empty_resource_fields = [
            ("resourceScheme", serde_json::json!("webview-panel")),
            ("resourceFilename", serde_json::json!("")),
            ("resourceExtname", serde_json::json!("")),
            ("resourceDirname", serde_json::json!("")),
            ("resourcePath", serde_json::json!("")),
            ("resourceLangId", serde_json::json!("")),
            ("resource", serde_json::json!("")),
            (
                "activeWebviewPanelId",
                serde_json::json!(panel.view_type),
            ),
        ];
        for (key, value) in empty_resource_fields {
            ctx.extra.insert(key.to_string(), value);
        }
        ctx
    }

    /// Parse `keybindings.json` once into valid cached entries plus warnings.
    /// Rebuilding the keymap later reuses these instead of touching disk.
    fn parse_user_keybindings(path: &Path) -> (Vec<ExtensionKeybinding>, Vec<String>) {
        let mut warnings = Vec::new();
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (Vec::new(), warnings);
            }
            Err(e) => {
                warnings.push(format!("{}: {e}", path.display()));
                return (Vec::new(), warnings);
            }
        };
        let value = match parse_jsonc(&text) {
            Ok(value) => value,
            Err(e) => {
                warnings.push(format!("{}: {e}", path.display()));
                return (Vec::new(), warnings);
            }
        };
        let items = match value {
            Value::Array(items) => items,
            _ => {
                warnings.push(format!("{}: expected a JSON array", path.display()));
                return (Vec::new(), warnings);
            }
        };
        let mut entries = Vec::new();
        for item in items {
            let raw: UserKeybindingRaw = match serde_json::from_value(item) {
                Ok(raw) => raw,
                Err(e) => {
                    warnings.push(format!("keybindings entry skipped: {e}"));
                    continue;
                }
            };
            if parse_sequence(&raw.key).is_none() {
                warnings.push(format!("keybindings: cannot parse key {:?}", raw.key));
                continue;
            }
            entries.push(ExtensionKeybinding {
                key: raw.key,
                command: raw.command,
                when: raw.when,
                mac: None,
                linux: None,
                win: None,
            });
        }
        (entries, warnings)
    }

    /// Rebuild the keymap from defaults, enabled extension contributions and
    /// the user's keybindings.json (in increasing priority order).
    pub(super) fn rebuild_keymap(&mut self) -> Vec<String> {
        let mut keymap = Keymap::with_defaults();
        let bindings: Vec<crate::model::keymap::ExtensionKeybinding> = self
            .extensions
            .iter()
            .filter(|ext| ext.enabled)
            .flat_map(|ext| {
                ext.keybindings.iter().map(|binding| {
                    crate::model::keymap::ExtensionKeybinding {
                        key: binding.key.clone(),
                        command: binding.command.clone(),
                        when: binding.when.clone(),
                        mac: binding.mac.clone(),
                        linux: binding.linux.clone(),
                        win: binding.win.clone(),
                    }
                })
            })
            .collect();
        let mut warnings = keymap.load_extension_bindings(&bindings);
        warnings.extend(keymap.load_extension_bindings(&self.keymap_user_bindings));
        warnings.extend(self.keymap_user_warnings.iter().cloned());
        self.keymap = keymap;
        warnings
    }

    /// Persist one user setting and refresh the extension host's settings
    /// snapshot without tearing down language servers. Used by command
    /// palette toggles that flip a single display or save preference.
    pub(super) fn persist_user_setting(&mut self, key: &str, value: Value) -> bool {
        match crate::model::settings::write_user_setting(&self.config_dir, key, value) {
            Ok(()) => {
                if let Some(host) = &self.exthost {
                    host.update_settings(crate::model::settings::raw_settings(
                        &self.config_dir,
                        self.workspace.root.as_deref(),
                    ));
                }
                true
            }
            Err(err) => {
                self.status_message = Some(format!("Setting update failed: {err}"));
                false
            }
        }
    }

    /// Remove one user setting and refresh the extension host snapshot.
    pub(super) fn persist_remove_user_setting(&mut self, key: &str) -> bool {
        match crate::model::settings::delete_user_setting(&self.config_dir, key) {
            Ok(()) => {
                if let Some(host) = &self.exthost {
                    host.update_settings(crate::model::settings::raw_settings(
                        &self.config_dir,
                        self.workspace.root.as_deref(),
                    ));
                }
                true
            }
            Err(err) => {
                self.status_message = Some(format!("Setting update failed: {err}"));
                false
            }
        }
    }

    /// Reload settings and keybindings from disk.
    pub fn reload_config(&mut self) {
        self.lsp_shutdown_all();
        let (settings, mut warnings) =
            Settings::load(&self.config_dir, self.workspace.root.as_deref());
        self.settings = settings;
        let (user_bindings, user_warnings) =
            Self::parse_user_keybindings(&user_keybindings_path(&self.config_dir));
        self.keymap_user_bindings = user_bindings;
        self.keymap_user_warnings = user_warnings;
        let key_warnings = self.rebuild_keymap();
        warnings.extend(key_warnings);
        self.apply_theme_state();
        if self.workspace.set_excludes(&self.settings.files_exclude) {
            self.workspace.reload();
        }
        if let Some(host) = &self.exthost {
            host.update_settings(crate::model::settings::raw_settings(
                &self.config_dir,
                self.workspace.root.as_deref(),
            ));
        }
        if !warnings.is_empty() {
            self.status_message = Some(format!("Config: {}", warnings.join("; ")));
        }
    }

    /// Called after a buffer was saved to `path`; config files reload.
    pub fn on_saved_path(&mut self, path: &Path) {
        let user_settings = user_settings_path(&self.config_dir);
        let user_keys = user_keybindings_path(&self.config_dir);
        let ws_settings = self
            .workspace
            .root
            .as_ref()
            .map(|r| r.join(".vscode").join("settings.json"));
        let bucode_settings = self
            .workspace
            .root
            .as_ref()
            .map(|r| crate::model::settings::workspace_settings_path(r));
        let debug_launch_json = self.workspace.root.as_ref().is_some_and(|root| {
            path == root.join(".vscode").join("launch.json")
                || path == root.join(".bucode").join("launch.json")
        });
        if path == user_settings
            || path == user_keys
            || Some(path.to_path_buf()) == ws_settings
            || Some(path.to_path_buf()) == bucode_settings
        {
            self.reload_config();
        }
        if debug_launch_json {
            self.reload_debug_configs();
        }
    }

    // ---- session -----------------------------------------------------------

    pub fn sidebar_name(view: SidebarView) -> &'static str {
        match view {
            SidebarView::Explorer => "Explorer",
            SidebarView::Search => "Search",
            SidebarView::SourceControl => "SourceControl",
            SidebarView::Run => "Run",
            SidebarView::Extensions => "Extensions",
            SidebarView::ExtensionView => "ExtensionView",
            SidebarView::Settings => "Settings",
        }
    }

    fn sidebar_from_name(name: &str) -> SidebarView {
        match name {
            "Search" => SidebarView::Search,
            "SourceControl" => SidebarView::SourceControl,
            "Run" => SidebarView::Run,
            "Extensions" => SidebarView::Extensions,
            "ExtensionView" => SidebarView::ExtensionView,
            _ => SidebarView::Explorer,
        }
    }

    pub fn schedule_session_save(&mut self) {
        self.session_dirty = true;
    }

    fn backup_path_for_path(&self, path: &Path) -> Option<PathBuf> {
        let name = crate::model::session::session_backup_name(path);
        crate::model::session::session_backup_path(
            &self.config_dir,
            self.workspace.root.as_deref(),
            &name,
        )
    }

    fn remove_backup_for_path(&self, path: &Path) {
        if let Some(backup) = self.backup_path_for_path(path) {
            let _ = std::fs::remove_file(backup);
        }
    }

    /// Drop the backup for one document and mark it as not backed up.
    fn clear_doc_backup(&mut self, idx: usize) {
        let path = self.docs.get(idx).and_then(|open| open.doc.path.clone());
        if let Some(path) = path {
            self.remove_backup_for_path(&path);
        }
        if let Some(open) = self.docs.get_mut(idx) {
            open.backup_version = None;
        }
    }

    /// Snapshot dirty saved files into hot-exit backup files. Asynchronous
    /// callers leave serialization to the background writer; synchronous
    /// callers (shutdown, tests) write atomically before the session JSON.
    fn capture_hot_exit_backups(&mut self, synchronous: bool) {
        let root = self.workspace.root.clone();
        let config = self.config_dir.clone();
        let mut writes: Vec<(PathBuf, String)> = Vec::new();
        for open in &mut self.docs {
            if open.restore_token.is_some() || !open.doc.dirty {
                continue;
            }
            let Some(path) = open.doc.path.clone() else {
                continue;
            };
            if open.backup_version == Some(open.doc.version) {
                continue;
            }
            let name = crate::model::session::session_backup_name(&path);
            let Some(backup_path) =
                crate::model::session::session_backup_path(&config, root.as_deref(), &name)
            else {
                continue;
            };
            let text = open.doc.text();
            open.backup_version = Some(open.doc.version);
            writes.push((backup_path, text));
        }
        for (path, text) in writes {
            if synchronous {
                let _ = crate::services::persist::write_atomic(&path, &text);
            } else {
                self.session_saver.schedule(path, text);
            }
        }
    }

    fn flush_hot_exit_backups(&mut self) {
        let root = self.workspace.root.clone();
        let config = self.config_dir.clone();
        let needs = self.docs.iter().any(|open| {
            open.restore_token.is_none()
                && open.doc.path.is_some()
                && open.doc.dirty
                && open.backup_version != Some(open.doc.version)
        });
        if !needs {
            return;
        }
        self.capture_hot_exit_backups(false);
        let state = self.build_session_state(root.as_deref());
        let path = session_path(&config, root.as_deref());
        self.session_saver
            .schedule_deferred(path, move || encode_session(&state));
        self.session_dirty = false;
    }

    fn start_hot_exit_scheduler(&mut self, cx: &mut Context<Self>) {
        let (tx, rx) = mpsc::channel::<Instant>();
        let ui = cx.ui_sender();
        let weak = cx.weak_entity();
        match std::thread::Builder::new()
            .name("bucode-hot-exit".into())
            .spawn(move || hot_exit_worker(rx, ui, weak))
        {
            Ok(thread) => {
                self.hot_exit_scheduler = Some(HotExitScheduler::new(tx, thread));
            }
            Err(_) => {
                self.hot_exit_scheduler = None;
            }
        }
    }

    fn hot_exit_after_render(&mut self, cx: &mut Context<Self>) {
        let needs = self.docs.iter().any(|open| {
            open.restore_token.is_none()
                && open.doc.path.is_some()
                && open.doc.dirty
                && open.backup_version != Some(open.doc.version)
        });
        if !needs {
            return;
        }
        if self.hot_exit_scheduler.is_none() {
            self.start_hot_exit_scheduler(cx);
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        let sent = self
            .hot_exit_scheduler
            .as_ref()
            .is_some_and(|scheduler| scheduler.schedule(deadline));
        if !sent {
            if let Some(mut scheduler) = self.hot_exit_scheduler.take() {
                scheduler.shutdown();
            }
            self.capture_hot_exit_backups(false);
            self.schedule_session_save();
            self.flush_session_if_dirty();
        }
    }

    fn build_session_state(&self, root: Option<&Path>) -> SessionState {
        let mut files = Vec::with_capacity(self.docs.len());
        for open in &self.docs {
            let deferred = open
                .restore_token
                .and_then(|token| self.deferred_docs.get(&token));
            let (cursor, anchor, scroll_x, scroll_y, folds) = match deferred {
                Some(meta) => (
                    meta.cursor,
                    meta.anchor,
                    meta.scroll_x,
                    meta.scroll_y,
                    meta.folds.clone(),
                ),
                None => (
                    open.doc.selection.cursor,
                    open.doc.selection.anchor,
                    open.scroll_x,
                    open.scroll_y,
                    sorted_folds(&open.folds),
                ),
            };
            let path = open.doc.path.as_ref().map(|p| {
                let rel = root.and_then(|r| p.strip_prefix(r).ok());
                rel.unwrap_or(p).to_string_lossy().into_owned()
            });
            let text = if open.doc.path.is_none() {
                Some(open.doc.text())
            } else {
                None
            };
            let backup = if open.doc.path.is_some()
                && open.doc.dirty
                && open.backup_version.is_some()
            {
                open.doc
                    .path
                    .as_deref()
                    .map(crate::model::session::session_backup_name)
            } else {
                None
            };
            files.push(SessionFile {
                path,
                untitled: open.untitled.clone(),
                text,
                dirty: open.doc.dirty,
                backup,
                cursor_line: cursor.line,
                cursor_col: cursor.col,
                anchor_line: anchor.line,
                anchor_col: anchor.col,
                scroll_x,
                scroll_y,
                folds,
                pinned: open.pinned,
            });
        }
        let debug_source_breakpoints = self
            .debug
            .breakpoints
            .all()
            .into_iter()
            .map(|bp| {
                let path = root
                    .and_then(|root| bp.path.strip_prefix(root).ok())
                    .unwrap_or(&bp.path)
                    .to_string_lossy()
                    .into_owned();
                PersistedSourceBreakpoint {
                    path,
                    line: bp.line,
                    column: bp.column,
                    enabled: bp.enabled,
                    condition: bp.condition,
                    hit_condition: bp.hit_condition,
                    log_message: bp.log_message,
                }
            })
            .collect();
        let debug_function_breakpoints = self
            .debug
            .function_breakpoints
            .iter()
            .map(|bp| PersistedFunctionBreakpoint {
                name: bp.name.clone(),
                condition: bp.condition.clone(),
                hit_condition: bp.hit_condition.clone(),
                enabled: bp.enabled,
            })
            .collect();
        let debug_data_breakpoints = self
            .debug
            .data_breakpoints
            .iter()
            .map(|bp| PersistedDataBreakpoint {
                data_id: bp.data_id.clone(),
                description: bp.description.clone(),
                access_type: bp.access_type.clone(),
                enabled: bp.enabled,
            })
            .collect();
        let debug_exception_filters = self
            .debug
            .exception_filters
            .iter()
            .map(|filter| PersistedExceptionFilter {
                id: filter.id.clone(),
                label: filter.label.clone(),
                default: filter.default,
                selected: filter.selected,
                supports_condition: filter.supports_condition,
                condition_description: filter.condition_description.clone(),
            })
            .collect();
        SessionState {
            version: 1,
            files,
            active: self.active,
            sidebar: Some(Self::sidebar_name(self.sidebar).to_string()),
            sidebar_visible: self.sidebar_visible,
            panel: Some(self.panel_tab.name().to_string()),
            panel_visible: self.panel_visible,
            debug_source_breakpoints,
            debug_function_breakpoints,
            debug_data_breakpoints,
            debug_exception_filters,
        }
    }

    /// Reload persisted debug breakpoints and exception-filter selections into
    /// the current workbench (used after folder changes and in tests).
    pub fn reload_debug_breakpoints(&mut self) {
        self.restore_debug_breakpoints();
    }

    /// Restore source/function/data breakpoints and exception-filter selections
    /// persisted in the workspace session file. Session-specific verification,
    /// adapter ids and hit counts are intentionally reset.
    pub(crate) fn restore_debug_breakpoints(&mut self) {
        let root = self.workspace.root.clone();
        let state = load_session(&self.config_dir, root.as_deref());
        self.restore_debug_breakpoints_from(state.as_ref());
    }

    fn restore_debug_breakpoints_from(&mut self, state: Option<&SessionState>) {
        self.debug.breakpoints.clear();
        self.debug.function_breakpoints.clear();
        self.debug.data_breakpoints.clear();
        self.debug.exception_filters.clear();
        let Some(state) = state else {
            return;
        };
        let root_dir = self.workspace.root.clone().unwrap_or_default();
        for bp in &state.debug_source_breakpoints {
            if bp.path.trim().is_empty() {
                continue;
            }
            let raw = PathBuf::from(&bp.path);
            let path = if raw.is_absolute() {
                raw
            } else {
                root_dir.join(raw)
            };
            let path = normalize_debug_path(&path);
            let line = bp.line;
            let column = bp.column;
            if self
                .debug
                .breakpoints
                .state_for_at(&path, line, column)
                .is_none()
            {
                self.debug.breakpoints.add_at(&path, line, column);
            }
            self.debug
                .breakpoints
                .set_enabled_at(&path, line, column, bp.enabled);
            self.debug.breakpoints.set_metadata_at(
                &path,
                line,
                column,
                bp.condition.clone(),
                bp.hit_condition.clone(),
                bp.log_message.clone(),
            );
        }
        self.debug.function_breakpoints = state
            .debug_function_breakpoints
            .iter()
            .map(|bp| FunctionBreakpoint {
                name: bp.name.clone(),
                condition: bp.condition.clone(),
                hit_condition: bp.hit_condition.clone(),
                enabled: bp.enabled,
                verified: false,
                dap_id: None,
                message: None,
            })
            .collect();
        self.debug.data_breakpoints = state
            .debug_data_breakpoints
            .iter()
            .map(|bp| DataBreakpoint {
                data_id: bp.data_id.clone(),
                description: bp.description.clone(),
                access_type: bp.access_type.clone(),
                enabled: bp.enabled,
                verified: false,
                dap_id: None,
                message: None,
            })
            .collect();
        self.debug.exception_filters = state
            .debug_exception_filters
            .iter()
            .map(|filter| ExceptionFilter {
                id: filter.id.clone(),
                label: filter.label.clone(),
                default: filter.default,
                selected: filter.selected,
                supports_condition: filter.supports_condition,
                condition_description: filter.condition_description.clone(),
            })
            .collect();
    }

    fn restore_session(&mut self, state: Option<&SessionState>) {
        self.deferred_docs.clear();
        self.navigation.clear();
        let Some(state) = state else {
            return;
        };
        struct RestoreEntry<'a> {
            source_idx: usize,
            file: &'a SessionFile,
            path: Option<PathBuf>,
            backup: Option<PathBuf>,
        }
        let workspace_root = self.workspace.root.clone();
        let root_dir = workspace_root.clone().unwrap_or_default();
        let config_dir = self.config_dir.clone();
        let mut entries: Vec<RestoreEntry<'_>> = Vec::new();
        for (source_idx, file) in state.files.iter().enumerate() {
            if let Some(p) = &file.path {
                let path = if Path::new(p).is_absolute() {
                    PathBuf::from(p)
                } else {
                    root_dir.join(p)
                };
                let backup = if file.dirty {
                    file.backup
                        .as_deref()
                        .and_then(|name| {
                            crate::model::session::session_backup_path(
                                &config_dir,
                                workspace_root.as_deref(),
                                name,
                            )
                        })
                        .filter(|backup| backup.is_file())
                } else {
                    None
                };
                if path.is_file() || backup.is_some() {
                    entries.push(RestoreEntry {
                        source_idx,
                        file,
                        path: Some(path),
                        backup,
                    });
                }
            } else if file.untitled.is_some() {
                entries.push(RestoreEntry {
                    source_idx,
                    file,
                    path: None,
                    backup: None,
                });
            }
        }
        if !entries.is_empty() {
            // `state.active` indexes the unfiltered session file list. Map it
            // by original position so a vanished earlier tab does not shift
            // the active tab onto a different document. If the active file
            // vanished, prefer the next surviving tab, then the last one.
            let requested_active = state.active.unwrap_or(0);
            let mut active = entries
                .iter()
                .position(|entry| entry.source_idx == requested_active)
                .or_else(|| {
                    entries
                        .iter()
                        .position(|entry| entry.source_idx > requested_active)
                })
                .unwrap_or(entries.len() - 1);
            let mut active_doc: Option<TextDocument> = None;
            while let Some(entry) = entries.get(active) {
                let Some(path) = entry.path.clone() else {
                    break;
                };
                let backup = entry.backup.clone();
                match load_restored_document(&path, backup.as_deref()) {
                    Ok(doc) => {
                        active_doc = Some(doc);
                        break;
                    }
                    Err(_) => {
                        entries.remove(active);
                        if entries.is_empty() {
                            break;
                        }
                        active = active.min(entries.len() - 1);
                    }
                }
            }
            if !entries.is_empty() {
                let mut docs = Vec::with_capacity(entries.len());
                for (idx, entry) in entries.iter().enumerate() {
                    let file = entry.file;
                    let anchor = Position::new(file.anchor_line, file.anchor_col);
                    let cursor = Position::new(file.cursor_line, file.cursor_col);
                    let scroll_x = file.scroll_x;
                    let scroll_y = file.scroll_y;
                    let folds = file.folds.clone();
                    let mut open = if let Some(path) = &entry.path {
                        if idx == active {
                            if let Some(doc) = active_doc.take() {
                                let mut open = OpenDoc::restored(
                                    doc, anchor, cursor, scroll_x, scroll_y, None,
                                );
                                open.folds = folds.into_iter().collect();
                                open.wrap_key = None;
                                open.backup_version =
                                    open.doc.dirty.then_some(open.doc.version);
                                open
                            } else {
                                self.deferred_placeholder(
                                    path,
                                    anchor,
                                    cursor,
                                    scroll_x,
                                    scroll_y,
                                    folds,
                                    entry.backup.clone(),
                                )
                            }
                        } else {
                            self.deferred_placeholder(
                                path,
                                anchor,
                                cursor,
                                scroll_x,
                                scroll_y,
                                folds,
                                entry.backup.clone(),
                            )
                        }
                    } else if let Some(name) = &file.untitled {
                        let text = file.text.as_deref().unwrap_or("");
                        let mut doc = TextDocument::from_text(None, text);
                        if file.dirty || !text.is_empty() {
                            doc.dirty = true;
                        }
                        if let Some(num) = name
                            .strip_prefix("Untitled-")
                            .and_then(|n| n.parse::<usize>().ok())
                        {
                            self.untitled_counter = self.untitled_counter.max(num);
                        }
                        let mut open = OpenDoc::restored(
                            doc,
                            anchor,
                            cursor,
                            scroll_x,
                            scroll_y,
                            Some(name.clone()),
                        );
                        open.folds = folds.into_iter().collect();
                        open.wrap_key = None;
                        open
                    } else {
                        continue;
                    };
                    open.pinned = file.pinned;
                    docs.push(open);
                }
                if !docs.is_empty() {
                    // Stable pinned-first partition while remapping active,
                    // because restored pinned state may not match file order.
                    let count = docs.len();
                    let mut remap = vec![0usize; count];
                    let mut is_pinned = vec![false; count];
                    let mut pinned = Vec::new();
                    let mut unpinned = Vec::new();
                    for (old, open) in docs.into_iter().enumerate() {
                        if open.pinned {
                            is_pinned[old] = true;
                            remap[old] = pinned.len();
                            pinned.push(open);
                        } else {
                            remap[old] = unpinned.len();
                            unpinned.push(open);
                        }
                    }
                    let pinned_len = pinned.len();
                    let mut docs = pinned;
                    docs.extend(unpinned);
                    for (old, slot) in remap.iter_mut().enumerate() {
                        if !is_pinned[old] {
                            *slot += pinned_len;
                        }
                    }
                    active = active
                        .min(count.saturating_sub(1))
                        .min(docs.len().saturating_sub(1));
                    active = remap.get(active).copied().unwrap_or(active);
                    self.docs = docs;
                    self.active = Some(active);
                }
            }
        }
        if let Some(sb) = &state.sidebar {
            if sb == "Settings" {
                // Settings is an editor page now; migrate legacy sessions to
                // the explorer sidebar and open the page once.
                self.sidebar = SidebarView::Explorer;
                self.settings_open = true;
            } else {
                self.sidebar = Self::sidebar_from_name(sb);
            }
        }
        self.sidebar_visible = state.sidebar_visible;
        if let Some(panel) = &state.panel {
            self.panel_tab = PanelTab::from_name(panel);
        }
        self.panel_visible = state.panel_visible;
        self.focus = FocusArea::Editor;
    }

    /// Flush the session synchronously (tests, shutdown).
    pub fn save_session_now(&mut self) {
        self.session_dirty = false;
        self.capture_hot_exit_backups(true);
        let root = self.workspace.root.clone();
        let state = self.build_session_state(root.as_deref());
        if let Some(json) = encode_session(&state) {
            let path = session_path(&self.config_dir, root.as_deref());
            let _ = self.session_saver.flush(&path, &json);
        }
    }

    fn start_autosave_scheduler(&mut self, cx: &mut Context<Self>) {
        if self.autosave_scheduler.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel::<AutosaveCommand>();
        let ui = cx.ui_sender();
        let weak = cx.weak_entity();
        match std::thread::Builder::new()
            .name("bucode-autosave".into())
            .spawn(move || autosave_worker(rx, ui, weak))
        {
            Ok(thread) => {
                self.autosave_scheduler = Some(AutosaveScheduler::new(tx, thread));
            }
            Err(e) => {
                self.push_output(format!("Autosave scheduler failed: {e}"));
            }
        }
    }

    /// Auto-save support: `files.autoSave: afterDelay` schedules a timer per
    /// dirty buffer when its version changes; `onFocusChange` saves dirty
    /// buffers when focus leaves the editor.
    fn autosave_after_render(&mut self, cx: &mut Context<Self>) {
        // Pending afterDelay timers become stale when auto-save is switched
        // away; their callbacks bail on the setting check, so drop the seen
        // versions here or switching back could suppress rescheduling.
        if self.settings.auto_save != "afterDelay" && !self.autosave_seen.is_empty() {
            self.autosave_seen.clear();
        }
        match self.settings.auto_save.as_str() {
            "afterDelay" => {
                let delay_ms = self.settings.auto_save_delay_ms.max(100);
                let mut to_schedule: Vec<(PathBuf, u64)> = Vec::new();
                let mut no_longer_dirty: Vec<PathBuf> = Vec::new();
                for open in &self.docs {
                    let Some(path) = open.doc.path.as_deref() else {
                        continue;
                    };
                    if !open.doc.dirty {
                        if self.autosave_seen.contains_key(path) {
                            no_longer_dirty.push(path.to_path_buf());
                        }
                        continue;
                    }
                    let version = open.doc.version;
                    if self.autosave_seen.get(path) == Some(&version) {
                        continue;
                    }
                    to_schedule.push((path.to_path_buf(), version));
                }
                for path in no_longer_dirty {
                    self.autosave_seen.remove(&path);
                }
                if !to_schedule.is_empty() {
                    if self.autosave_scheduler.is_none() {
                        self.start_autosave_scheduler(cx);
                    }
                    let deadline = Instant::now() + Duration::from_millis(delay_ms);
                    let mut scheduled: Vec<(PathBuf, u64)> = Vec::new();
                    let mut send_failed = false;
                    if let Some(scheduler) = self.autosave_scheduler.as_ref() {
                        for (path, version) in &to_schedule {
                            let command = AutosaveCommand::Schedule {
                                path: path.clone(),
                                version: *version,
                                deadline,
                            };
                            if scheduler.schedule(command) {
                                scheduled.push((path.clone(), *version));
                            } else {
                                send_failed = true;
                                break;
                            }
                        }
                    } else {
                        send_failed = true;
                    }
                    for (path, version) in scheduled {
                        self.autosave_seen.insert(path, version);
                    }
                    if send_failed {
                        if let Some(mut scheduler) = self.autosave_scheduler.take() {
                            scheduler.shutdown();
                        }
                        // A dead scheduler must not silently drop edits: save
                        // the due dirty versions immediately instead.
                        for (path, version) in to_schedule {
                            let Some(idx) = self.docs.iter().position(|o| {
                                o.doc.path.as_ref() == Some(&path)
                            }) else {
                                continue;
                            };
                            if self.docs[idx].doc.dirty
                                && self.docs[idx].doc.version == version
                            {
                                self.save_doc_with_reason(idx, true);
                            }
                        }
                    }
                }
                self.focus_was_editor = self.focus == FocusArea::Editor;
            }
            "onFocusChange" => {
                let focus_is_editor = self.focus == FocusArea::Editor;
                if self.focus_was_editor && !focus_is_editor {
                    let indices: Vec<usize> = self
                        .docs
                        .iter()
                        .enumerate()
                        .filter(|(_, o)| o.doc.dirty && o.doc.path.is_some())
                        .map(|(i, _)| i)
                        .collect();
                    for idx in indices {
                        self.save_doc_with_reason(idx, true);
                    }
                }
                self.focus_was_editor = focus_is_editor;
            }
            _ => {
                self.focus_was_editor = self.focus == FocusArea::Editor;
            }
        }
    }

    pub(super) fn ensure_watcher(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.root.clone() else {
            if self.watcher.is_some() || self.watcher_root.is_some() {
                self.watcher = None;
                self.watcher_root = None;
                self.watcher_generation = self.watcher_generation.wrapping_add(1);
            }
            self.watcher_retry_root = None;
            self.watcher_retry_after = None;
            self.watcher_failures = 0;
            return;
        };
        if self.watcher_root.as_deref() == Some(root.as_path()) {
            return;
        }
        if self.watcher_retry_root.as_deref() != Some(root.as_path()) {
            self.watcher_retry_root = None;
            self.watcher_retry_after = None;
            self.watcher_failures = 0;
        } else if self
            .watcher_retry_after
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            return;
        }
        // Retire any watcher for the previous root and invalidate callbacks
        // that were already queued for the UI thread.
        self.watcher = None;
        self.watcher_root = None;
        self.watcher_generation = self.watcher_generation.wrapping_add(1);
        let generation = self.watcher_generation;
        let root_mtime = std::fs::metadata(&root).and_then(|m| m.modified()).ok();
        let callback_root = root.clone();
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let callback: WatchCallback = Arc::new(move |events| {
            let sender = sender.clone();
            let root = callback_root.clone();
            sender.send(move |app| {
                weak.update(app, |wb, cx| {
                    wb.on_watch_event(generation, &root, events, cx);
                    cx.notify();
                });
            });
        });
        let ready_sender = cx.ui_sender();
        let ready_weak = cx.weak_entity();
        let ready_root = root.clone();
        self.watcher_root = Some(root.clone());
        let started = FileWatcher::start_async(&root, callback, move |result| {
            ready_sender.send(move |app| {
                ready_weak.update(app, |wb, cx| {
                    if wb.watcher_generation != generation
                        || wb.watcher_root.as_deref() != Some(ready_root.as_path())
                        || wb.workspace.root.as_deref() != Some(ready_root.as_path())
                    {
                        return;
                    }
                    match result {
                        Ok(()) => {
                            wb.watcher_failures = 0;
                            wb.watcher_retry_root = None;
                            wb.watcher_retry_after = None;
                            // Catch changes that landed between the startup
                            // snapshot and the watcher becoming ready.
                            let now_mtime = std::fs::metadata(&ready_root)
                                .and_then(|m| m.modified())
                                .ok();
                            if root_mtime.is_some() && now_mtime != root_mtime {
                                wb.workspace.reload();
                                wb.refresh_git(cx);
                                cx.notify();
                            }
                        }
                        Err(e) => {
                            wb.watcher = None;
                            wb.watcher_root = None;
                            wb.schedule_watcher_retry(&ready_root);
                            wb.push_output(format!(
                                "File watcher failed for {}: {e}",
                                ready_root.display()
                            ));
                            cx.notify();
                        }
                    }
                });
            });
        });
        match started {
            Ok(watcher) => self.watcher = Some(watcher),
            Err(e) => {
                self.watcher = None;
                self.watcher_root = None;
                self.schedule_watcher_retry(&root);
                self.push_output(format!("File watcher failed for {}: {e}", root.display()));
            }
        }
    }

    fn schedule_watcher_retry(&mut self, root: &Path) {
        self.watcher_failures = self.watcher_failures.saturating_add(1);
        let shift = self.watcher_failures.saturating_sub(1).min(5);
        let delay = Duration::from_millis(500u64.saturating_mul(1u64 << shift));
        self.watcher_retry_root = Some(root.to_path_buf());
        self.watcher_retry_after = Some(Instant::now() + delay);
    }

    fn on_watch_event(
        &mut self,
        generation: u64,
        root: &Path,
        events: Vec<WatchEvent>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.watcher_generation
            || self.workspace.root.as_deref() != Some(root)
        {
            return;
        }
        let root = root.to_path_buf();
        if let Some(host) = &self.exthost {
            for event in &events {
                host.file_system_event(event.kind.as_str(), &event.path);
            }
        }
        let paths: Vec<PathBuf> = events.into_iter().map(|event| event.path).collect();
        let mut touched_tree = false;
        let mut settings_touched = false;
        let mut extension_state_touched = false;
        let mut launch_json_touched = false;
        for path in &paths {
            let rel = path.strip_prefix(&root).ok();
            let inside_git = rel
                .map(|r| r.components().any(|c| c.as_os_str() == ".git"))
                .unwrap_or(false);
            if !inside_git {
                touched_tree = true;
            }
            if let Some(rel) = rel {
                if rel == Path::new(".vscode/settings.json")
                    || rel == Path::new(".bucode/settings.json")
                {
                    settings_touched = true;
                }
                if rel == Path::new(".bucode/extensions.json") {
                    extension_state_touched = true;
                }
                if rel == Path::new(".vscode/launch.json")
                    || rel == Path::new(".bucode/launch.json")
                {
                    launch_json_touched = true;
                }
            }
        }
        if touched_tree {
            self.workspace.reload();
        }
        if extension_state_touched {
            self.reset_exthost_for_workspace();
        }
        if launch_json_touched {
            self.reload_debug_configs();
        }
        if settings_touched {
            let (fresh, _) = Settings::load(&self.config_dir, Some(&root));
            if fresh != self.settings {
                self.reload_config();
            }
        }
        // Open documents changed on disk: reload clean ones, warn on dirty ones.
        for idx in 0..self.docs.len() {
            if self.docs[idx].restore_token.is_some() {
                continue;
            }
            let Some(path) = self.docs[idx].doc.path.clone() else {
                continue;
            };
            let key = Self::diag_key(&path);
            let changed = paths
                .iter()
                .any(|p| p == &path || Self::diag_key(p) == key);
            if !changed {
                continue;
            }
            if self.docs[idx].doc.dirty {
                self.status_message = Some(format!(
                    "{} changed on disk; keeping unsaved buffer",
                    self.docs[idx].doc.name()
                ));
                continue;
            }
            match self.docs[idx].doc.reload_from_disk() {
                Ok(true) => {
                    self.docs[idx].reset_caches_after_reload();
                    let lang = self.docs[idx].doc.language;
                    self.lsp_did_close(&path, lang);
                    self.lsp_did_open(idx);
                    self.find.index = 0;
                    self.status_message =
                        Some(format!("Reloaded {} from disk", self.docs[idx].doc.name()));
                    self.ensure_cursor_visible();
                }
                Ok(false) => {}
                Err(e) => {
                    self.status_message = Some(format!("Reload failed: {e}"));
                }
            }
        }
        self.refresh_git(cx);
    }

    fn flush_session_if_dirty(&mut self) {
        if !self.session_dirty {
            return;
        }
        self.session_dirty = false;
        let root = self.workspace.root.clone();
        let state = self.build_session_state(root.as_deref());
        let path = session_path(&self.config_dir, root.as_deref());
        // Encode JSON on the writer thread after the debounce window; the UI
        // thread only snapshots the session state.
        self.session_saver
            .schedule_deferred(path, move || encode_session(&state));
    }
}

/// Delete the word before the cursor in a single-line prompt (`Ctrl+Backspace`).
pub(super) fn delete_word_backward(text: &mut String) {
    while text.ends_with(char::is_whitespace) {
        text.pop();
    }
    let cut = text
        .char_indices()
        .rev()
        .find(|(_, ch)| ch.is_whitespace())
        .map(|(idx, ch)| idx + ch.len_utf8())
        .unwrap_or(0);
    text.truncate(cut);
}

/// Delete the word after the cursor in a single-line prompt (`Ctrl+Delete`).
pub(super) fn delete_word_forward(text: &mut String) {
    let cut = text
        .char_indices()
        .find(|(_, ch)| !ch.is_whitespace())
        .map(|(start, _)| {
            let rest = &text[start..];
            start
                + rest
                    .char_indices()
                    .find(|(_, ch)| ch.is_whitespace())
                    .map(|(idx, _)| idx)
                    .unwrap_or(rest.len())
        })
        .unwrap_or(0);
    text.drain(..cut);
}

pub(crate) fn expand_home(value: &str) -> PathBuf {
    let v = value.trim();
    if v == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = v.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(v)
}

impl Workbench {
    fn resize_editor_split(
        &mut self,
        node_id: usize,
        boundary: usize,
        x: f32,
        y: f32,
        window: &mut Window,
    ) {
        let Some(split) = self.split.as_mut() else {
            return;
        };
        let orientation = split
            .layout
            .orientation_of(node_id)
            .unwrap_or(SplitOrientation::Horizontal);
        let bounds_id = format!("editor-split-{node_id}");
        let bounds = window.bounds_of(&bounds_id);
        let rel = if let Some(bounds) = bounds {
            if orientation == SplitOrientation::Horizontal {
                ((x - bounds.origin.x) / bounds.size.width.max(1.0)).clamp(0.0, 1.0)
            } else {
                ((y - bounds.origin.y) / bounds.size.height.max(1.0)).clamp(0.0, 1.0)
            }
        } else if orientation == SplitOrientation::Horizontal {
            ((x - self.geom.vp_x) / self.geom.vp_w.max(1.0)).clamp(0.0, 1.0)
        } else {
            ((y - self.geom.vp_y) / self.geom.vp_h.max(1.0)).clamp(0.0, 1.0)
        };
        if split.layout.adjust(node_id, boundary, rel) {
            split.sync_geometry();
            self.schedule_session_save();
        }
    }

    fn update_resize(&mut self, x: f32, y: f32, window: &mut Window) {
        match self.resize_drag {
            Some(ResizeDrag::Sidebar) => {
                let max = (self.geom.win_w * 0.55).max(260.0);
                self.sidebar_w = (x - self.activity_bar_width()).clamp(160.0, max);
                self.schedule_session_save();
            }
            Some(ResizeDrag::EditorSplit { node_id, boundary }) => {
                self.resize_editor_split(node_id, boundary, x, y, window)
            }
            Some(ResizeDrag::ChatSidebar) => {
                let max = (self.geom.win_w * 0.6).max(CHAT_SIDEBAR_MIN_W);
                self.chat_sidebar_w = (self.geom.win_w - x).clamp(CHAT_SIDEBAR_MIN_W, max);
            }
            Some(ResizeDrag::Panel) => {
                // Manual resizing docks the panel and leaves maximized mode.
                self.panel_maximized = false;
                let status_h = self.status_bar_height();
                let max = (self.geom.win_h - TITLE_H - TAB_H - status_h - 120.0).max(120.0);
                let proposed = self.geom.win_h - status_h - y;
                self.panel_h = proposed.clamp(100.0, max);
                self.schedule_session_save();
            }
            None => {}
        }
    }

    fn render_chat_sidebar_resizer(&mut self, cx: &mut Context<Self>) -> Div {
        let dragging = self.resize_drag == Some(ResizeDrag::ChatSidebar);
        let class = if dragging {
            "resizer resizer-v resizer-chat dragging"
        } else {
            "resizer resizer-v resizer-chat"
        };
        div()
            .id("chat-sidebar-resizer")
            .class(class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    window.set_pointer_capture(cx);
                    this.resize_drag = Some(ResizeDrag::ChatSidebar);
                    cx.notify();
                }),
            )
            .on_double_click(cx.listener(|this, _, _, cx| {
                this.chat_sidebar_w = CHAT_SIDEBAR_W;
                cx.notify();
            }))
    }

    fn render_sidebar_resizer(&mut self, cx: &mut Context<Self>) -> Div {
        let dragging = self.resize_drag == Some(ResizeDrag::Sidebar);
        let class = if dragging {
            "resizer resizer-v dragging"
        } else {
            "resizer resizer-v"
        };
        div()
            .id("sidebar-resizer")
            .class(class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    window.set_pointer_capture(cx);
                    this.resize_drag = Some(ResizeDrag::Sidebar);
                    cx.notify();
                }),
            )
            .on_double_click(cx.listener(|this, _, _, cx| {
                this.sidebar_w = SIDEBAR_W;
                this.schedule_session_save();
                cx.notify();
            }))
    }
}

// ==========================================================================
// Render

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let vs = window.viewport_size();
        let win_w = vs.width.0.max(320.0);
        let win_h = vs.height.0.max(240.0);
        self.schedule_first_paint(cx);
        // Never render a deferred placeholder: hydrate the active tab now
        // (restored active files are normally loaded before the first frame).
        while let Some(idx) = self.active {
            if self
                .docs
                .get(idx)
                .and_then(|o| o.restore_token)
                .is_none()
            {
                break;
            }
            if !self.ensure_doc_hydrated(idx) {
                if self.docs.is_empty() {
                    break;
                }
                continue;
            }
        }
        self.sync_navigation_location(navigation::NavReason::Normal);
        let hydration_done = self.first_paint_done && self.deferred_docs.is_empty();
        self.flush_session_if_dirty();
        self.hot_exit_after_render(cx);
        if hydration_done {
            self.ensure_lsp_services(cx);
        }
        self.lsp_sync_changes();
        if hydration_done {
            self.ensure_watcher(cx);
        }
        self.ensure_git_status(cx);
        if hydration_done {
            self.ensure_exthost(cx);
            if self.exthost_ready {
                if self.exthost_ready_synced {
                    self.sync_exthost_documents();
                } else {
                    // The Ready handler already performed the initial sync.
                    self.exthost_ready_synced = true;
                }
            } else {
                self.exthost_ready_synced = false;
            }
        }
        self.flush_ext_clipboard(window);
        if let Some((command, args)) = self.pending_view_command.take() {
            self.execute_command_with_args(&command, &args, window, cx);
        }
        self.flush_pending_uris(window, cx);
        self.sync_inline_completion_activity();
        self.flush_inline_completion_request();
        self.flush_pending_completion(cx);
        self.flush_pending_signature_help(cx);
        self.poll_document_language_features();
        self.flush_pending_on_type_formatting();
        self.autosave_after_render(cx);
        let sidebar_w = if self.sidebar_shown() { self.sidebar_w } else { 0.0 };
        let resizer_w = if self.sidebar_shown() { 4.0 } else { 0.0 };
        let vp_x = self.activity_bar_width() + sidebar_w + resizer_w;
        let breadcrumb_h = if self.breadcrumbs_visible() {
            BREADCRUMB_H
        } else {
            0.0
        };
        let title_h = if self.titlebar_shown() { TITLE_H } else { 0.0 };
        let tabs_h = if self.tabs_visible() { TAB_H } else { 0.0 };
        let vp_y = title_h + tabs_h + breadcrumb_h;
        let panel_h = if self.panel_shown() { self.panel_h } else { 0.0 };
        let panel_resizer_h = if self.panel_shown() { 4.0 } else { 0.0 };
        let chat_sidebar_w = if self.chat_sidebar_shown() {
            self.chat_sidebar_w
        } else {
            0.0
        };
        let chat_resizer_w = if self.chat_sidebar_shown() { 4.0 } else { 0.0 };
        self.geom = Geom {
            vp_x,
            vp_y,
            vp_w: (win_w - vp_x - chat_sidebar_w - chat_resizer_w).max(100.0),
            vp_h: (win_h - vp_y - self.status_bar_height() - panel_h - panel_resizer_h)
                .max(80.0),
            win_w,
            win_h,
        };

        // Measure the monospace advance with a hidden probe. The first layout
        // has no bounds yet, so ask for one more frame until it settles.
        let mut remeasure = false;
        let has_probe = self.active.is_some();
        if has_probe {
            if let Some(b) = window.bounds_of("charprobe") {
                let cw = b.size.width / 10.0;
                if cw > 1.0 {
                    if (cw - self.char_w).abs() > 0.005 {
                        self.char_w = cw;
                        remeasure = true;
                    }
                    self.char_measured = true;
                }
            } else if self.probe_attempts < 6 {
                self.probe_attempts += 1;
                window.refresh();
            }
        }
        if remeasure && self.probe_attempts < 6 {
            self.probe_attempts += 1;
            window.refresh();
        }

        let need_focus = window.focused_id() != Some("app");
        if need_focus {
            window.focus_id("app");
        }
        self.refresh_window_title();
        window.set_window_title(&self.title_cache.title);

        let digits = self
            .active
            .map(|i| self.docs[i].doc.line_count().to_string().len())
            .unwrap_or(2)
            .max(2);
        self.gutter_w = if self.settings.line_numbers {
            (digits as f32 * self.char_w + 26.0).max(52.0)
        } else {
            12.0
        };
        self.refresh_active_wrap();

        let mut main = div().class("main");
        if self.activity_bar_shown() {
            main = main.child(self.render_activity(cx));
        }
        if self.sidebar_shown() {
            main = main
                .child(self.render_sidebar(cx))
                .child(self.render_sidebar_resizer(cx));
        }
        main = main.child(self.render_editor_col(window, cx));
        if self.chat_sidebar_shown() {
            main = main
                .child(self.render_chat_sidebar_resizer(cx))
                .child(self.render_chat_sidebar(cx));
        }

        if self.preview_color_theme != self.preview_theme_key {
            self.preview_theme_decls = match &self.preview_color_theme {
                Some(theme) => themes::shared_theme_decls(theme.css()),
                None => Arc::from(Vec::<blenderui::css::Decl>::new()),
            };
            self.preview_theme_key = self.preview_color_theme.clone();
        }
        let theme_decls: &[blenderui::css::Decl] = if self.preview_color_theme.is_some() {
            self.preview_theme_decls.as_ref()
        } else {
            self.theme_decls.as_slice()
        };
        let app_class = {
            let rendered_theme = self.rendered_color_theme();
            format!(
                "app theme-{} color-theme-{}",
                rendered_theme.kind.css_class(),
                rendered_theme.slug()
            )
        };
        let mut root = body()
            .id("app")
            .class(app_class)

            .style(theme_decls)
            .child(style().child(CSS))
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| {
                this.handle_key(e, window, cx);
            }));
        if self.titlebar_shown() {
            root = root.child(self.render_titlebar(cx));
        }
        root = root.child(main);

        if self.status_bar_shown() {
            root = root.child(self.render_statusbar(cx));
        }

        if let Some(layer) = self.render_debug_toolbar(cx) {
            root = root.child(layer);
        }
        if let Some(layer) = self.render_menu_layer(cx) {
            root = root.child(layer);
        }
        if let Some(layer) = self.render_editor_tab_menu_layer(cx) {
            root = root.child(layer);
        }
        if let Some(layer) = self.render_context_menu_layer(cx) {
            root = root.child(layer);
        }
        if let Some(layer) = self.render_ext_view_menu_layer(cx) {
            root = root.child(layer);
        }
        if let Some(layer) = self.render_ext_notifications(cx) {
            root = root.child(layer);
        }
        if let Some(layer) = self.render_overlay(cx) {
            root = root.child(layer);
        }
        if let Some(notes) = self.render_notifications(cx) {
            root = root.child(notes);
        }
        if let Some(layer) = self.render_notification_center(cx) {
            root = root.child(layer);
        }
        if let Some(layer) = self.render_progress_notifications(cx) {
            root = root.child(layer);
        }
        if self.tab_drag.is_some() {
            self.capture_tab_layout(window);
        }
        if self.explorer_drag.is_some() {
            self.capture_explorer_layout(window);
        }
        // Only attach window-wide pointer listeners while a pointer drag is
        // active; an idle workbench pays nothing for mouse motion/up events.
        if self.resize_drag.is_some() || self.tab_drag.is_some() || self.explorer_drag.is_some() {
            let weak = cx.weak_entity();
            root = root.on_mouse_event::<MouseMoveEvent>(move |e, phase, window, app| {
                if !phase.bubble() {
                    return;
                }
                let (x, y) = (e.position.x.0, e.position.y.0);
                let modifiers = e.modifiers;
                weak.update(app, |this, cx| {
                    if this.resize_drag.is_some() {
                        this.update_resize(x, y, window);
                        cx.notify();
                        return;
                    }
                    if this.tab_drag.is_some() {
                        this.update_tab_drag(x, y, window, cx);
                        cx.notify();
                        return;
                    }
                    if this.explorer_drag.is_some() {
                        this.update_explorer_drag(x, y, modifiers, window, cx);
                        cx.notify();
                    }
                });
            });
            root = root.on_mouse_event::<MouseUpEvent>(move |e, phase, _, app| {
                if !phase.bubble() || e.button != MouseButton::Left {
                    return;
                }
                weak.update(app, |this, cx| {
                    let mut changed = false;
                    if this.resize_drag.take().is_some() {
                        changed = true;
                    }
                    if this.tab_drag.is_some() {
                        this.finish_tab_drag();
                        changed = true;
                    }
                    if this.explorer_drag.is_some() {
                        this.finish_explorer_drag(cx);
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                });
            });
        }
        self.clear_doc_changes();
        root
    }
}

impl Drop for Workbench {
    fn drop(&mut self) {
        if let Some(mut scheduler) = self.autosave_scheduler.take() {
            scheduler.shutdown();
        }
        if let Some(mut scheduler) = self.hot_exit_scheduler.take() {
            scheduler.shutdown();
        }
        if let Some(mut scheduler) = self.search_scheduler.take() {
            // Cancel any in-flight scan before joining the worker.
            self.search_token.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            scheduler.shutdown();
        }
        if let Some(mut scheduler) = self.search_replace_scheduler.take() {
            self.search_replace_token
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            scheduler.shutdown();
        }
        if let Some(mut scheduler) = self.ext_marketplace_scheduler.take() {
            scheduler.shutdown();
        }
        let unsaved_backups = self.docs.iter().any(|open| {
            open.doc.path.is_some()
                && open.doc.dirty
                && open.backup_version != Some(open.doc.version)
        });
        if self.session_dirty || unsaved_backups {
            self.save_session_now();
        }
        let deferred_debug_acks = self.debug.shutdown();
        for request_id in deferred_debug_acks {
            self.send_debug_ack(
                request_id,
                false,
                Some("debug session ended".into()),
                None,
            );
        }
        if let Some(host) = &self.exthost {
            host.shutdown();
        }
        self.lsp_shutdown_all();
        if let Some(view) = &self.terminal {
            if let Some(session) = &view.session {
                session.kill();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn session_file(path: &str) -> SessionFile {
        SessionFile {
            path: Some(path.to_string()),
            untitled: None,
            text: None,
            dirty: false,
            backup: None,
            cursor_line: 0,
            cursor_col: 0,
            anchor_line: 0,
            anchor_col: 0,
            scroll_x: 0.0,
            scroll_y: 0.0,
            folds: Vec::new(),
            pinned: false,
        }
    }

    #[test]
    fn refresh_max_line_cols_tracks_non_typing_edits() {
        let doc = TextDocument::from_text(None, "short\n");
        let mut open = OpenDoc::blank(doc, 0.0, 0.0, None, None);
        assert_eq!(open.max_line_cols, 5);
        open.doc
            .apply_edit(Position::new(0, 0), Position::new(0, 5), "a much longer line");
        open.refresh_max_line_cols();
        assert_eq!(open.max_line_cols, 18);
        let end = open.doc.line_len(0);
        open.doc
            .apply_edit(Position::new(0, 0), Position::new(0, end), "x");
        open.refresh_max_line_cols();
        assert_eq!(open.max_line_cols, 1);
    }

    #[test]
    fn split_geometry_tracks_widths_heights_and_group_edges() {
        let mut split = EditorSplit::single(vec![0], Some(0));
        split.split_group(0, Some(0), SplitOrientation::Vertical);
        assert_eq!(split.ratios, vec![1.0, 1.0]);
        assert_eq!(split.heights, vec![0.5, 0.5]);
        assert_eq!(split.layout.group_edges(0), (false, false));
        assert_eq!(split.layout.group_edges(1), (false, true));

        split.split_group(1, Some(0), SplitOrientation::Horizontal);
        assert_eq!(split.ratios, vec![1.0, 0.5, 0.5]);
        assert_eq!(split.heights, vec![0.5, 0.5, 0.5]);
        assert_eq!(split.layout.group_edges(1), (false, true));
        assert_eq!(split.layout.group_edges(2), (true, true));
    }

    #[test]
    fn no_workspace_session_is_persisted() {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "bucode-wb-nows-{}-{id}",
            std::process::id()
        ));
        let cfg = base.join("cfg");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&cfg).unwrap();

        let mut wb = Workbench::new_with_config(None, Some(cfg.clone()));
        assert!(wb.workspace.root.is_none());
        wb.new_untitled();
        wb.docs[0].doc.insert_text("scratch");
        wb.flush_session_if_dirty();
        wb.session_saver.flush_pending();

        let loaded = load_session(&cfg, None).expect("no-workspace session");
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files[0].untitled.as_deref(), Some("Untitled-1"));
        assert_eq!(loaded.files[0].text.as_deref(), Some("scratch"));

        drop(wb);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn close_tab_now_remaps_split_groups_and_clears_empty_split() {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let cfg = std::env::temp_dir().join(format!(
            "bucode-wb-close-split-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cfg);
        let mut wb = Workbench::new_with_config(None, Some(cfg.clone()));
        for _ in 0..3 {
            wb.new_untitled();
        }
        let mut split = EditorSplit::single(vec![0, 1, 2], Some(0));
        split.split_group(0, Some(1), SplitOrientation::Horizontal);
        wb.split = Some(split);
        wb.active = Some(0);

        wb.close_tab_now(0);
        assert_eq!(wb.docs.len(), 2);
        let split = wb.split.as_ref().expect("split remains with two groups");
        for group in &split.groups {
            for &tab in &group.tabs {
                assert!(tab < wb.docs.len(), "stale tab index {tab}");
            }
            if let Some(active) = group.active {
                assert!(active < wb.docs.len(), "stale active index {active}");
            }
        }

        // Closing the remaining documents through the same path must drop the
        // split instead of leaving dangling indices.
        wb.close_tab_now(1);
        wb.close_tab_now(0);
        assert!(wb.docs.is_empty());
        assert!(wb.split.is_none());
        assert_eq!(wb.active, None);
        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn restore_legacy_settings_sidebar_migrates_to_editor_page() {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let cfg = std::env::temp_dir().join(format!(
            "bucode-wb-settings-sidebar-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cfg);
        let mut wb = Workbench::new_with_config(None, Some(cfg.clone()));
        let state = SessionState {
            sidebar: Some("Settings".to_string()),
            ..Default::default()
        };
        wb.restore_session(Some(&state));
        assert_eq!(wb.sidebar, SidebarView::Explorer);
        assert!(wb.settings_open);
        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn close_all_prompts_for_dirty_buffers() {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let cfg = std::env::temp_dir().join(format!(
            "bucode-wb-close-all-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cfg);
        let mut wb = Workbench::new_with_config(None, Some(cfg.clone()));
        wb.new_untitled();
        wb.docs[0].doc.insert_text("unsaved");
        wb.request_close_all();
        assert!(matches!(
            &wb.overlay,
            Overlay::Confirm(state) if matches!(state.action, ConfirmAction::CloseAll)
        ));
        assert_eq!(wb.docs.len(), 1);
        wb.close_all_now();
        assert!(wb.docs.is_empty());
        assert_eq!(wb.active, None);
        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn open_folder_flushes_old_session_and_restores_new_one() {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "bucode-wb-openfolder-{}-{id}",
            std::process::id()
        ));
        let root_a = base.join("a");
        let root_b = base.join("b");
        let cfg = base.join("cfg");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(root_a.join("a.txt"), "A").unwrap();
        std::fs::write(root_b.join("b.txt"), "B").unwrap();
        let canonical_a = root_a.canonicalize().unwrap();
        let canonical_b = root_b.canonicalize().unwrap();
        let b_state = SessionState {
            files: vec![session_file("b.txt")],
            active: Some(0),
            ..Default::default()
        };
        let b_path = session_path(&cfg, Some(&canonical_b));
        std::fs::create_dir_all(b_path.parent().unwrap()).unwrap();
        std::fs::write(&b_path, encode_session(&b_state).unwrap()).unwrap();

        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                })),
                ..Default::default()
            };
            let cfg = cfg.clone();
            let root_a = canonical_a.clone();
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(move |_| Workbench::new_with_config(Some(&root_a), Some(cfg)))
                })
                .unwrap();
            h.update(cx, |wb, window, cx| {
                wb.load_file(&canonical_a.join("a.txt"));
                assert_eq!(wb.docs.len(), 1);
                wb.open_input(
                    InputPurpose::OpenFolder,
                    "Open Folder",
                    &root_b.to_string_lossy(),
                );
                wb.submit_input(window, cx);
                assert_eq!(wb.workspace.root.as_deref(), Some(canonical_b.as_path()));
                assert_eq!(wb.docs.len(), 1);
                assert_eq!(
                    wb.docs[0].doc.path.as_deref(),
                    Some(canonical_b.join("b.txt").as_path())
                );
                assert_eq!(wb.docs[0].doc.text(), "B");
            });
        });

        let old = load_session(&cfg, Some(&canonical_a)).expect("old session saved");
        assert_eq!(old.files.len(), 1);
        assert_eq!(old.files[0].path.as_deref(), Some("a.txt"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_session_maps_active_across_missing_tabs() {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "bucode-wb-restore-{}-{id}",
            std::process::id()
        ));
        let root = base.join("ws");
        let cfg = base.join("cfg");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(root.join("a.txt"), "A").unwrap();
        std::fs::write(root.join("c.txt"), "C").unwrap();

        let mut wb = Workbench::new_with_config(None, Some(cfg));
        wb.workspace.open(root).unwrap();

        // The missing middle tab must not shift the active tab onto a.txt.
        let state = SessionState {
            files: vec![
                session_file("a.txt"),
                session_file("missing.txt"),
                session_file("c.txt"),
            ],
            active: Some(2),
            ..Default::default()
        };
        wb.restore_session(Some(&state));
        assert_eq!(wb.docs.len(), 2);
        assert_eq!(wb.active, Some(1));
        assert_eq!(wb.docs[1].doc.text(), "C");
        assert!(
            wb.docs[0].restore_token.is_some(),
            "inactive restored tab should be deferred"
        );

        // If the active file itself vanished, activate the next surviving tab.
        let state = SessionState {
            files: vec![
                session_file("a.txt"),
                session_file("gone.txt"),
                session_file("c.txt"),
            ],
            active: Some(1),
            ..Default::default()
        };
        wb.restore_session(Some(&state));
        assert_eq!(wb.docs.len(), 2);
        assert_eq!(wb.active, Some(1));
        assert_eq!(wb.docs[1].doc.text(), "C");

        drop(wb);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn deferred_session_hydration_restores_inactive_tab_and_services() {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "bucode-wb-hydrate-{}-{id}",
            std::process::id()
        ));
        let root = base.join("ws");
        let cfg = base.join("cfg");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(root.join("inactive.txt"), "alpha\nbeta").unwrap();
        std::fs::write(root.join("active.txt"), "active").unwrap();

        let mut inactive = session_file("inactive.txt");
        inactive.anchor_line = 0;
        inactive.anchor_col = 1;
        inactive.cursor_line = 1;
        inactive.cursor_col = 2;
        inactive.scroll_y = 42.0;
        let state = SessionState {
            files: vec![inactive, session_file("active.txt")],
            active: Some(1),
            ..Default::default()
        };
        let canonical_root = root.canonicalize().unwrap();
        let path = session_path(&cfg, Some(&canonical_root));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, encode_session(&state).unwrap()).unwrap();

        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(Some(&root), Some(cfg.clone())))
                })
                .unwrap();
            let w = h.id;
            {
                let wb = h.root().read(cx);
                assert_eq!(wb.docs.len(), 2);
                assert_eq!(wb.active, Some(1));
                assert!(wb.docs[0].restore_token.is_some());
                assert_eq!(wb.deferred_docs.len(), 1);
                assert!(!wb.first_paint_done);
                assert!(wb.watcher.is_none());
                assert!(wb.exthost.is_none());
            }
            let start = std::time::Instant::now();
            loop {
                cx.run_pending();
                cx.draw(w);
                if h.root().read(cx).deferred_docs.is_empty() {
                    break;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "deferred hydration timed out"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            // Next frame observes hydration completion and starts gated
            // services such as the file watcher.
            cx.draw(w);
            {
                let wb = h.root().read(cx);
                assert_eq!(wb.docs.len(), 2);
                assert!(wb.docs[0].restore_token.is_none());
                assert_eq!(wb.docs[0].doc.text(), "alpha\nbeta");
                assert_eq!(wb.docs[0].doc.cursor(), Position::new(1, 2));
                assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 1));
                assert_eq!(wb.docs[0].scroll_y, 42.0);
                assert!(wb.first_paint_done);
                assert!(wb.watcher.is_some());
                assert!(wb.exthost.is_none());
                assert!(wb.lsp_clients.is_empty());
            }
        });
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn key_context_exposes_focused_view_for_builtin_viewlets() {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "bucode-wb-focused-view-{}-{id}",
            std::process::id()
        ));
        let cfg = base.join("cfg");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&cfg).unwrap();
        let mut wb = Workbench::new_with_config(None, Some(cfg));
        wb.sidebar_visible = true;
        wb.sidebar = SidebarView::Explorer;
        wb.focus = FocusArea::Explorer;
        let ctx = wb.key_context();
        assert_eq!(
            ctx.focused_view.as_deref(),
            Some("workbench.explorer.fileView")
        );
        assert!(ctx.eval("focusedView == workbench.explorer.fileView"));

        wb.sidebar = SidebarView::SourceControl;
        assert_eq!(wb.key_context().focused_view.as_deref(), Some("workbench.scm"));
        wb.sidebar = SidebarView::Run;
        assert_eq!(
            wb.key_context().focused_view.as_deref(),
            Some("workbench.debug.welcome")
        );
        wb.sidebar_visible = false;
        assert_eq!(wb.key_context().focused_view, None);
        assert!(wb.key_context().eval("!focusedView"));

        drop(wb);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn key_context_exposes_debug_and_capability_keys() {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "bucode-wb-context-{}-{id}",
            std::process::id()
        ));
        let cfg = base.join("cfg");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&cfg).unwrap();
        let mut wb = Workbench::new_with_config(None, Some(cfg));

        let ctx = wb.key_context();
        assert!(ctx.eval("!inDebugMode"));
        assert!(ctx.eval("debugState == inactive"));
        assert!(ctx.eval("!debugType"));
        assert!(ctx.eval(
            "shellExecutionSupported && processExecutionSupported && customExecutionSupported"
        ));
        assert!(ctx.eval("!notebookEditorFocused"));
        // Built-in debug/capability keys are resolved from fields/constants
        // rather than inserted into the cloned extension context map.
        assert!(ctx.extra.get("inDebugMode").is_none());
        assert!(ctx.extra.get("debugState").is_none());
        assert!(ctx.extra.get("debugType").is_none());
        assert!(ctx.extra.get("shellExecutionSupported").is_none());

        wb.debug.status = DebugStatus::Starting;
        wb.debug.session_type = Some("node".into());
        let ctx = wb.key_context();
        assert!(ctx.eval("inDebugMode"));
        assert!(ctx.eval("debugState == initializing"));
        assert!(ctx.eval("debugType == node"));

        wb.debug.status = DebugStatus::Running;
        let ctx = wb.key_context();
        assert!(ctx.eval("inDebugMode"));
        assert!(ctx.eval("debugState == running"));
        assert!(ctx.eval("debugType == node"));

        wb.debug.status = DebugStatus::Paused;
        let ctx = wb.key_context();
        assert!(ctx.eval("inDebugMode"));
        assert!(ctx.eval("debugState == stopped"));
        assert!(ctx.eval("debugType == node"));

        // A finished session (even with a stale session_type) publishes
        // inactive/false and omits debugType.
        wb.debug.status = DebugStatus::Terminated;
        let ctx = wb.key_context();
        assert!(ctx.eval("!inDebugMode"));
        assert!(ctx.eval("debugState == inactive"));
        assert!(ctx.eval("!debugType"));
        assert!(ctx.eval("debugType != node"));

        drop(wb);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn key_context_exposes_workspace_state_platform_and_active_editor() {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "bucode-wb-workspace-context-{}-{id}",
            std::process::id()
        ));
        let root = base.join("ws");
        let cfg = base.join("cfg");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        let file = root.join("main.txt");
        std::fs::write(&file, "hello").unwrap();

        let mut wb = Workbench::new_with_config(None, Some(cfg));
        let ctx = wb.key_context();
        assert!(ctx.eval("workbenchState == empty"));
        assert!(ctx.eval("workspaceFolderCount == 0"));
        assert!(ctx.eval("!activeEditor"));
        let platform = if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "macos") {
            "mac"
        } else {
            "linux"
        };
        assert!(ctx.eval(&format!("workspacePlatform == {platform}")));
        assert!(ctx.eval("workspacePlatform != webworker"));

        wb.workspace.open(root).unwrap();
        let ctx = wb.key_context();
        assert!(ctx.eval("workbenchState == folder"));
        assert!(ctx.eval("workspaceFolderCount == 1"));

        wb.load_file(&file);
        assert!(wb.active.is_some());
        let ctx = wb.key_context();
        assert!(ctx.eval("activeEditor == workbench.editors.files.textFileEditor"));
        assert!(ctx.extra.get("activeEditor").is_none());
        assert!(ctx.extra.get("workbenchState").is_none());

        // Settings replaces the active editor pane while keeping the
        // workspace state.
        wb.settings_open = true;
        wb.active_webview = None;
        assert!(wb
            .key_context()
            .eval("activeEditor == workbench.editor.settings2"));
        wb.settings_open = false;
        wb.keybindings_open = true;
        assert!(wb
            .key_context()
            .eval("activeEditor == workbench.editor.keybindings"));
        wb.keybindings_open = false;

        // Webview panels and custom editors use the webview editor pane id.
        let webview = ExtWebviewPanel {
            id: "webview".into(),
            view_type: "acme.webview".into(),
            ..Default::default()
        };
        let panel_ctx = wb.key_context_for_webview_panel(&webview);
        assert!(panel_ctx.eval("activeEditor == WebviewEditor"));
        assert!(panel_ctx.eval("activeWebviewPanelId == acme.webview"));
        let custom = ExtWebviewPanel {
            id: "custom".into(),
            view_type: "acme.drawio".into(),
            resource_path: Some(file),
            ..Default::default()
        };
        let panel_ctx = wb.key_context_for_webview_panel(&custom);
        assert!(panel_ctx.eval("activeEditor == WebviewEditor"));
        assert!(panel_ctx.eval("activeCustomEditorId == acme.drawio"));

        drop(wb);
        let _ = std::fs::remove_dir_all(&base);
    }
}
