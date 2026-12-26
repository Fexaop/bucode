//! The workbench: one view per window that owns every model and draws the
//! VS Code-like shell: title bar, activity bar, side bar, editor area, status
//! bar and the command palette overlay.
//!
//! Views live in submodules as `impl Workbench` blocks. The data models stay
//! UI-free under `crate::model`.

mod debug;
mod editor;
mod extensions;
mod git;
mod lsp;
mod overlay;
mod panel;
mod settings;
mod sidebar;
mod statusbar;
mod themes;
mod titlebar;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use blenderui::prelude::*;

use crate::model::commands::CommandGroup;
use crate::model::debug::{DebugState, LaunchConfig};
use crate::model::document::{Position, TextDocument, display_col, raw_col_for_display};
use crate::model::extension_state::ExtensionState;
use crate::model::git::GitStatus;
use crate::model::keymap::{Chord, KeyContext, Keymap};
use crate::model::session::{SessionFile, SessionState, encode_session, load_session, session_path};
use crate::model::settings::{
    Settings, Theme, config_dir, user_keybindings_path, user_settings_path,
};
use crate::model::syntax::Language;
use crate::model::theme::{ColorTheme, IconTheme};
use crate::model::workspace::{SearchHit, Workspace};
use crate::services::DebouncedWriter;
use crate::services::dap::DapClient;
use crate::services::lsp::{
    CodeActionItem, CompletionItem, Diagnostic, LspClient, LspLocation, LspRequestTag, SymbolItem,
};
use crate::services::pty::TerminalSession;
use crate::services::exthost::{CommandContribution, ExtensionHost, ExtensionInfo};
use crate::services::watcher::{FileWatcher, WatchCallback};
use std::sync::Arc;
use crate::model::terminal::TerminalModel;

const CSS: &str = include_str!("theme.css");

pub const TITLE_H: f32 = 35.0;
pub const TAB_H: f32 = 35.0;
pub const BREADCRUMB_H: f32 = 22.0;
pub const STATUS_H: f32 = 22.0;
pub const ACTIVITY_W: f32 = 48.0;
pub const SIDEBAR_W: f32 = 280.0;
pub const LINE_H: f32 = 19.0;
pub const FONT_SIZE: f32 = 13.0;
pub const TEXT_PAD: f32 = 12.0;
pub const DEFAULT_CHAR_W: f32 = 7.8;
pub const PANEL_H: f32 = 230.0;
pub const DEBUG_TOOLBAR_H: f32 = 28.0;
pub const TERM_FONT: f32 = 12.0;
pub const TERM_LINE_H: f32 = 16.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarView {
    Explorer,
    Search,
    SourceControl,
    RunDebug,
    Extensions,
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
    ScmInput,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsScope {
    User,
    Workspace,
}

#[derive(Clone, Debug)]
pub struct MinimapBar {
    pub row: usize,
    pub width: f32,
    /// 0 = text, 1 = comment, 2 = keyword.
    pub kind: u8,
}

#[derive(Clone, Debug)]
pub struct MinimapCache {
    pub version: u64,
    pub rows: usize,
    pub bars: Rc<Vec<MinimapBar>>,
}

pub struct OpenDoc {
    pub doc: TextDocument,
    pub scroll_x: f32,
    pub scroll_y: f32,
    /// Display name for buffers that have never been saved.
    pub untitled: Option<String>,
    /// Cached maximum display width over the first 5,000 lines; clamp_scroll
    /// uses it so each wheel event does O(1) work instead of rescanning lines.
    pub max_line_cols: usize,
    /// Cached minimap bars keyed by document version and row count.
    pub minimap: Option<MinimapCache>,
    /// Cached word-wrap/fold layout (None when wrapping is off, no folds are
    /// active, or the file is above the wrap line limit).
    pub wrap: Option<crate::model::viewmap::WrapLayout>,
    /// (document version, wrap columns, hash of folded starts)
    wrap_key: Option<(u64, usize, u64)>,
    /// Fold ranges `(start, end)` (inclusive hidden end) detected for this doc.
    pub fold_ranges: Vec<(usize, usize)>,
    fold_ranges_version: Option<u64>,
    /// Starts of range-folded logical lines.
    pub folds: HashSet<usize>,
    /// Additional cursor positions for multi-cursor editing (the document's
    /// own cursor/selection is the primary cursor).
    pub extra_cursors: Vec<Position>,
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
    Branches,
    ColorTheme,
    IconTheme,
    Symbols,
    WorkspaceSymbols,
    References,
    CodeActions,
}

#[derive(Clone, Debug)]
pub enum PalettePayload {
    Command(&'static str),
    File(PathBuf),
    Branch(String),
    Theme(Theme),
    NamedColorTheme(String),
    IconTheme(String),
    ExtensionCommand(String),
    Location {
        path: PathBuf,
        line: usize,
        utf16_col: u32,
    },
    CodeAction(usize),
}

/// Inline rename widget opened by F2 after `textDocument/prepareRename`.
#[derive(Clone, Debug)]
pub struct RenameState {
    pub path: PathBuf,
    pub line: usize,
    /// Character columns of the symbol range (clamped to one line).
    pub start_col: usize,
    pub end_col: usize,
    /// LSP position used for the rename request.
    pub lsp_line: u32,
    pub lsp_character: u32,
    pub value: String,
    pub original: String,
    pub select_all: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeDrag {
    Sidebar,
    Panel,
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
    pub selected: usize,
    pub items: Vec<PaletteItem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputPurpose {
    OpenFolder,
    SaveAs,
    GoToLine,
    TerminalShell,
    NewBranch,
}

#[derive(Debug)]
pub struct InputState {
    pub title: String,
    pub value: String,
    pub purpose: InputPurpose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreakpointField {
    Condition,
    HitCondition,
    LogMessage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DebugInputTarget {
    BreakpointField {
        path: PathBuf,
        line: usize,
        field: BreakpointField,
    },
    AddWatch,
}

#[derive(Debug)]
pub struct DebugInputState {
    pub title: String,
    pub value: String,
    pub target: DebugInputTarget,
}

/// Right-click menu for a source breakpoint, positioned in window coords.
#[derive(Clone, Debug)]
pub struct BreakpointMenuState {
    pub path: PathBuf,
    pub line: usize,
    pub x: f32,
    pub y: f32,
}

/// One item rendered by an extension `window.showQuickPick` prompt.
#[derive(Clone, Debug)]
pub struct ExtQuickPickItemState {
    pub label: String,
    pub description: Option<String>,
    pub detail: Option<String>,
    pub picked: bool,
}

#[derive(Debug)]
pub struct ExtQuickPickState {
    pub request_id: i64,
    pub title: Option<String>,
    pub placeholder: Option<String>,
    pub items: Vec<ExtQuickPickItemState>,
    /// Indices into `items` matching the current filter, in item order.
    pub filtered: Vec<usize>,
    pub query: String,
    pub selected: usize,
    pub can_pick_many: bool,
    /// Checked state per item, indexed like `items`.
    pub checked: Vec<bool>,
}

#[derive(Debug)]
pub struct ExtInputBoxState {
    pub request_id: i64,
    pub title: Option<String>,
    pub prompt: Option<String>,
    pub placeholder: Option<String>,
    pub value: String,
    pub password: bool,
}

#[derive(Debug)]
pub enum ExtPrompt {
    QuickPick(ExtQuickPickState),
    InputBox(ExtInputBoxState),
}

#[derive(Clone, Debug)]
pub enum ConfirmAction {
    CloseTab(usize),
    DiscardFile { rel_path: String, untracked: bool },
}

#[derive(Debug)]
pub struct ConfirmState {
    pub message: String,
    pub action: ConfirmAction,
}

#[derive(Debug)]
pub enum Overlay {
    None,
    Palette(PaletteState),
    Input(InputState),
    DebugInput(DebugInputState),
    Confirm(ConfirmState),
    ExtQuickPick(ExtQuickPickState),
    ExtInputBox(ExtInputBoxState),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelTab {
    Problems,
    Output,
    DebugConsole,
    Terminal,
}

impl PanelTab {
    pub fn name(self) -> &'static str {
        match self {
            PanelTab::Problems => "Problems",
            PanelTab::Output => "Output",
            PanelTab::DebugConsole => "Debug Console",
            PanelTab::Terminal => "Terminal",
        }
    }

    pub fn from_name(name: &str) -> PanelTab {
        match name {
            "Problems" => PanelTab::Problems,
            "Debug Console" | "DebugConsole" => PanelTab::DebugConsole,
            "Terminal" => PanelTab::Terminal,
            _ => PanelTab::Output,
        }
    }
}

pub struct TerminalView {
    pub model: TerminalModel,
    pub session: Option<TerminalSession>,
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

#[derive(Clone, Debug)]
pub struct CompletionState {
    pub items: Vec<CompletionItem>,
    /// Indices into `items` that match `query`, in server order.
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub query: String,
    /// Start of the identifier being completed (replaced on accept).
    pub prefix_start: Position,
    pub pos: Position,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct ExtStatusItem {
    pub text: String,
    pub tooltip: Option<String>,
    pub command: Option<String>,
    pub visible: bool,
}

#[derive(Clone, Debug)]
pub struct HoverState {
    pub text: String,
    pub pos: Position,
    pub path: PathBuf,
}

#[derive(Debug, Default)]
pub struct FindState {
    pub open: bool,
    pub query: String,
    pub case_sensitive: bool,
    pub index: usize,
    pub replace_open: bool,
    pub replace: String,
    pub focus_replace: bool,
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

    pub sidebar: SidebarView,
    pub sidebar_visible: bool,
    /// Resizable sidebar width and bottom-panel height in logical pixels.
    pub sidebar_w: f32,
    pub panel_h: f32,
    pub resize_drag: Option<ResizeDrag>,
    pub focus: FocusArea,
    pub overlay: Overlay,
    pub menu: Option<CommandGroup>,
    pub find: FindState,
    pub dragging: bool,

    pub search_query: String,
    pub search_results: Vec<SearchHit>,
    pub search_searched: bool,
    pub search_running: bool,
    pub search_case_sensitive: bool,
    pub search_whole_word: bool,
    search_generation: u64,
    search_token: Arc<std::sync::atomic::AtomicU64>,

    pub status_message: Option<String>,

    pub settings: Settings,
    pub config_dir: PathBuf,
    pub keymap: Keymap,
    pub pending_chords: Vec<Chord>,
    session_dirty: bool,
    session_saver: DebouncedWriter,

    pub lsp_clients: HashMap<Language, LspClient>,
    lsp_spawning: HashSet<Language>,
    lsp_failed: HashSet<Language>,
    pub diagnostics: HashMap<PathBuf, Vec<Diagnostic>>,
    pub completion: Option<CompletionState>,
    pub hover: Option<HoverState>,
    pub lsp_output: Vec<String>,
    formatting_before_save: bool,
    pub symbols: Vec<SymbolItem>,
    pub workspace_symbols: Vec<SymbolItem>,
    pub references: Vec<LspLocation>,
    pub code_actions: Vec<CodeActionItem>,
    pub rename: Option<RenameState>,
    autosave_seen: HashMap<PathBuf, u64>,
    focus_was_editor: bool,

    pub panel_visible: bool,
    pub panel_tab: PanelTab,
    pub terminal: Option<TerminalView>,
    terminal_generation: u64,

    pub debug: DebugState,
    pub launch_configs: Vec<LaunchConfig>,
    pub launch_error: Option<String>,
    debug_client: Option<DapClient>,
    debug_generation: u64,
    debug_initialized: bool,
    debug_config: Option<LaunchConfig>,
    pub debug_bp_menu: Option<BreakpointMenuState>,

    watcher: Option<FileWatcher>,
    watcher_root: Option<PathBuf>,
    watcher_generation: u64,

    pub git_status: GitStatus,
    pub git_branches: Vec<String>,
    pub scm_amend: bool,
    pub scm_more_open: bool,
    pub scm_message: String,
    git_root: Option<PathBuf>,
    git_generation: u64,

    pub exthost: Option<ExtensionHost>,
    exthost_root: Option<PathBuf>,
    pub exthost_ready: bool,
    pub extensions: Vec<ExtensionInfo>,
    pub ext_commands: Vec<CommandContribution>,
    pub ext_status_items: std::collections::BTreeMap<String, ExtStatusItem>,
    pub ext_menu: Option<String>,
    ext_open_docs: HashMap<PathBuf, u64>,
    ext_active: Option<(PathBuf, u64)>,
    ext_request_counter: i64,
    /// Pending extension language-provider requests keyed by request id, with
    /// the target language used for "no language server" fallback messages.
    ext_provider_pending: HashMap<i64, (LspRequestTag, Option<Language>)>,
    /// Extension `showQuickPick` / `showInputBox` prompts waiting for the
    /// current overlay to close.
    ext_prompt_queue: VecDeque<ExtPrompt>,

    /// Built-in and extension-contributed themes.
    pub builtin_color_themes: Vec<ColorTheme>,
    pub extension_color_themes: Vec<ColorTheme>,
    pub builtin_icon_themes: Vec<IconTheme>,
    pub extension_icon_themes: Vec<IconTheme>,
    pub active_color_theme: ColorTheme,
    pub active_icon_theme: IconTheme,
    pub theme_css: String,
    /// Temporary theme shown while hovering a palette row (not persisted).
    pub preview_color_theme: Option<ColorTheme>,
    pub preview_icon_theme: Option<IconTheme>,
    /// Global / workspace extension enable-disable state.
    pub extension_state: ExtensionState,

    /// Graphical Settings editor tab (VS Code-style full page).
    pub settings_open: bool,
    pub settings_query: String,
    pub settings_scope: SettingsScope,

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
        let (_, mut warnings) = Settings::load(&config_dir, None);
        let mut keymap = Keymap::with_defaults();
        warnings.extend(keymap.load_user(&user_keybindings_path(&config_dir)));
        let mut wb = Workbench {
            workspace: Workspace::new(),
            docs: Vec::new(),
            active: None,
            untitled_counter: 0,
            sidebar: SidebarView::Explorer,
            sidebar_visible: true,
            sidebar_w: SIDEBAR_W,
            panel_h: PANEL_H,
            resize_drag: None,
            focus: FocusArea::Editor,
            overlay: Overlay::None,
            menu: None,
            find: FindState::default(),
            dragging: false,
            search_query: String::new(),
            search_results: Vec::new(),
            search_searched: false,
            search_running: false,
            search_case_sensitive: false,
            search_whole_word: false,
            search_generation: 0,
            search_token: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            status_message: None,
            settings: Settings::default(),
            config_dir: config_dir.clone(),
            keymap,
            pending_chords: Vec::new(),
            session_dirty: false,
            session_saver: DebouncedWriter::new(),
            lsp_clients: HashMap::new(),
            lsp_spawning: HashSet::new(),
            lsp_failed: HashSet::new(),
            diagnostics: HashMap::new(),
            completion: None,
            hover: None,
            lsp_output: Vec::new(),
            formatting_before_save: false,
            symbols: Vec::new(),
            workspace_symbols: Vec::new(),
            references: Vec::new(),
            code_actions: Vec::new(),
            rename: None,
            autosave_seen: HashMap::new(),
            focus_was_editor: true,
            panel_visible: false,
            panel_tab: PanelTab::Output,
            terminal: None,
            terminal_generation: 0,
            debug: DebugState::default(),
            launch_configs: Vec::new(),
            launch_error: None,
            debug_client: None,
            debug_generation: 0,
            debug_initialized: false,
            debug_config: None,
            debug_bp_menu: None,
            watcher: None,
            watcher_root: None,
            watcher_generation: 0,
            git_status: GitStatus::default(),
            git_branches: Vec::new(),
            scm_amend: false,
            scm_more_open: false,
            scm_message: String::new(),
            git_root: None,
            git_generation: 0,
            exthost: None,
            exthost_root: None,
            exthost_ready: false,
            extensions: Vec::new(),
            ext_commands: Vec::new(),
            ext_status_items: std::collections::BTreeMap::new(),
            ext_menu: None,
            ext_open_docs: HashMap::new(),
            ext_active: None,
            ext_request_counter: 0,
            ext_provider_pending: HashMap::new(),
            ext_prompt_queue: VecDeque::new(),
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
            preview_color_theme: None,
            preview_icon_theme: None,
            extension_state: ExtensionState::default(),
            settings_open: false,
            settings_query: String::new(),
            settings_scope: SettingsScope::User,
            geom: Geom::default(),
            char_w: DEFAULT_CHAR_W,
            char_measured: false,
            probe_attempts: 0,
            gutter_w: 52.0,
        };
        let explicit_file = initial.is_some_and(|p| p.is_file());
        if let Some(path) = initial {
            // Relative CLI paths (e.g. `bucode README.md`) need the current
            // directory prefix before deriving the workspace folder; an empty
            // parent path would otherwise leave the workspace unopened.
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(path))
                    .unwrap_or_else(|_| path.to_path_buf())
            };
            if path.is_dir() {
                let _ = wb.workspace.open(path);
            } else if path.is_file() {
                if let Some(parent) = path.parent() {
                    let _ = wb.workspace.open(parent.to_path_buf());
                }
                wb.load_file(&path);
            }
        }
        // Workspace settings override the user layer.
        let (settings, ws_warnings) = Settings::load(&config_dir, wb.workspace.root.as_deref());
        warnings.extend(ws_warnings);
        wb.settings = settings;
        wb.extension_state =
            ExtensionState::load(&config_dir, wb.workspace.root.as_deref());
        wb.apply_theme_state();
        if wb.workspace.set_excludes(&wb.settings.files_exclude) {
            wb.workspace.reload();
        }
        if !explicit_file && wb.workspace.root.is_some() {
            wb.restore_session();
        }
        wb.refresh_launch_configs();
        if !warnings.is_empty() {
            wb.status_message = Some(format!("Config: {}", warnings.join("; ")));
        }
        wb
    }

    pub fn active_doc(&self) -> Option<&OpenDoc> {
        self.active.and_then(|i| self.docs.get(i))
    }

    pub fn active_doc_mut(&mut self) -> Option<&mut OpenDoc> {
        let i = self.active?;
        self.docs.get_mut(i)
    }

    // ---- documents --------------------------------------------------------

    /// Loads a file into a tab (or activates its existing tab).
    pub fn load_file(&mut self, path: &Path) {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if let Some(i) = self
            .docs
            .iter()
            .position(|o| o.doc.path.as_deref() == Some(path.as_path()))
        {
            self.active = Some(i);
            self.focus = FocusArea::Editor;
            return;
        }
        match TextDocument::open(&path) {
            Ok(doc) => {
                let idx = self.docs.len();
                let max_line_cols = compute_max_line_cols(&doc);
                self.docs.push(OpenDoc {
                    doc,
                    scroll_x: 0.0,
                    scroll_y: 0.0,
                    untitled: None,
                    max_line_cols,
                    minimap: None,
                    wrap: None,
                    wrap_key: None,
                    fold_ranges: Vec::new(),
                    fold_ranges_version: None,
                    folds: HashSet::new(),
                    extra_cursors: Vec::new(),
                });
                self.active = Some(idx);
                self.focus = FocusArea::Editor;
                self.find.index = 0;
                self.workspace.reveal(&path);
                self.status_message = None;
                if !self.char_measured {
                    self.probe_attempts = 0;
                }
                self.schedule_session_save();
            }
            Err(e) => {
                self.status_message = Some(format!("Cannot open {}: {}", path.display(), e));
            }
        }
    }

    pub fn new_untitled(&mut self) {
        self.untitled_counter += 1;
        let doc = TextDocument::empty();
        let untitled = Some(format!("Untitled-{}", self.untitled_counter));
        self.docs.push(OpenDoc {
            doc,
            scroll_x: 0.0,
            scroll_y: 0.0,
            untitled,
            max_line_cols: 0,
            minimap: None,
            wrap: None,
            wrap_key: None,
            fold_ranges: Vec::new(),
            fold_ranges_version: None,
            folds: HashSet::new(),
            extra_cursors: Vec::new(),
        });
        self.active = Some(self.docs.len() - 1);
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
        let n = self.docs.len();
        if n < 2 {
            return;
        }
        let cur = self.active.unwrap_or(0).min(n - 1);
        let next = if delta >= 0 {
            (cur + 1) % n
        } else {
            (cur + n - 1) % n
        };
        self.activate_doc(next);
    }

    pub fn activate_doc(&mut self, idx: usize) {
        if idx < self.docs.len() {
            self.active = Some(idx);
            self.focus = FocusArea::Editor;
            self.find.index = 0;
            self.schedule_session_save();
        }
    }

    fn close_tab_now(&mut self, idx: usize) {
        if idx >= self.docs.len() {
            return;
        }
        if let Some(open) = self.docs.get(idx) {
            if let Some(path) = open.doc.path.clone() {
                let lang = open.doc.language;
                self.lsp_did_close(&path, lang);
            }
        }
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
        self.schedule_session_save();
    }

    fn delete_selected_lines(&mut self) {
        let Some(open) = self.active_doc_mut() else {
            return;
        };
        let (a, b) = open
            .doc
            .selected_range()
            .unwrap_or((open.doc.cursor(), open.doc.cursor()));
        let first = a.line.min(b.line);
        let last = a.line.max(b.line).min(open.doc.line_count().saturating_sub(1));
        let line_count = open.doc.line_count();
        if first == 0 && last + 1 >= line_count {
            let end = Position::new(last, open.doc.line_len(last));
            open.doc.apply_edit(Position::new(0, 0), end, "");
            open.doc.set_cursor(Position::new(0, 0), false);
        } else if last + 1 < line_count {
            let start = Position::new(first, 0);
            let end = Position::new(last + 1, 0);
            open.doc.apply_edit(start, end, "");
            open.doc.set_cursor(Position::new(first.min(open.doc.line_count().saturating_sub(1)), 0), false);
        } else {
            let start = Position::new(first.saturating_sub(1), open.doc.line_len(first.saturating_sub(1)));
            let end = Position::new(last, open.doc.line_len(last));
            open.doc.apply_edit(start, end, "");
            open.doc.set_cursor(start, false);
        }
        self.ensure_cursor_visible();
    }

    fn request_close_tab(&mut self, idx: usize) {
        let Some(open) = self.docs.get(idx) else {
            return;
        };
        if open.doc.dirty {
            self.overlay = Overlay::Confirm(ConfirmState {
                message: format!(
                    "Do you want to save the changes you made to {}?",
                    self.doc_display_name(idx)
                ),
                action: ConfirmAction::CloseTab(idx),
            });
        } else {
            self.close_tab_now(idx);
        }
    }

    fn save_active(&mut self) {
        let Some(idx) = self.active else { return };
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
        let Some(path) = self.docs.get(idx).and_then(|o| o.doc.path.clone()) else {
            return;
        };
        if self.settings.format_on_save && !self.formatting_before_save {
            let lang = self.docs[idx].doc.language;
            let lsp_ready = self
                .lsp_clients
                .get(&lang)
                .is_some_and(|c| c.is_initialized());
            if lsp_ready || (self.exthost_ready && !self.lsp_clients.contains_key(&lang)) {
                self.formatting_before_save = true;
                if self.lsp_request_formatting_for(idx, path, true) {
                    return;
                }
                self.formatting_before_save = false;
            }
        }
        match self.docs[idx].doc.save() {
            Ok(()) => {
                self.status_message = Some(format!("Saved {}", self.docs[idx].doc.name()));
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

    fn save_as_prompt(&mut self) {
        let Some(idx) = self.active else { return };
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
        self.menu = None;
        match id {
            "file.new" => self.new_untitled(),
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
            "file.close_editor" => {
                if self.settings_open {
                    self.settings_open = false;
                    self.focus = FocusArea::Editor;
                } else if let Some(idx) = self.active {
                    self.request_close_tab(idx);
                }
            }
            "file.close_all" => {
                let open_docs: Vec<(PathBuf, Language)> = self
                    .docs
                    .iter()
                    .filter_map(|o| o.doc.path.clone().map(|p| (p, o.doc.language)))
                    .collect();
                for (path, lang) in open_docs {
                    self.lsp_did_close(&path, lang);
                }
                self.docs.clear();
                self.active = None;
                self.completion = None;
                self.hover = None;
                self.schedule_session_save();
            }
            "edit.undo" => {
                if let Some(open) = self.active_doc_mut() {
                    open.doc.undo();
                }
                self.ensure_cursor_visible();
            }
            "edit.delete_line" => self.delete_selected_lines(),
            "edit.redo" => {
                if let Some(open) = self.active_doc_mut() {
                    open.doc.redo();
                }
                self.ensure_cursor_visible();
            }
            "edit.cut" => {
                if let Some(open) = self.active_doc_mut() {
                    let text = open.doc.delete_selection();
                    if !text.is_empty() {
                        window.write_clipboard(&text);
                    }
                }
                self.ensure_cursor_visible();
            }
            "edit.copy" => {
                if let Some(open) = self.active_doc() {
                    let text = open.doc.selected_text();
                    if !text.is_empty() {
                        window.write_clipboard(&text);
                    }
                }
            }
            "edit.paste" => {
                if let Some(text) = window.read_clipboard() {
                    if let Some(open) = self.active_doc_mut() {
                        open.doc.insert_text(&text);
                    }
                    self.ensure_cursor_visible();
                }
            }
            "edit.find" => self.open_find(),
            "edit.replace" => self.open_find_replace(),
            "edit.toggle_comment" => {
                if let Some(open) = self.active_doc_mut() {
                    open.doc.toggle_line_comment();
                }
                self.ensure_cursor_visible();
            }
            "selection.select_all" => {
                if let Some(open) = self.active_doc_mut() {
                    open.doc.select_all();
                }
            }
            "view.command_palette" => self.open_palette(PaletteMode::Command),
            "view.quick_open" => self.open_palette(PaletteMode::QuickOpen),
            "view.next_editor" => self.cycle_editor(1),
            "view.prev_editor" => self.cycle_editor(-1),
            "view.toggle_sidebar" => {
                self.sidebar_visible = !self.sidebar_visible;
            }
            "view.toggle_panel" => {
                if self.panel_visible {
                    self.panel_visible = false;
                    if matches!(self.focus, FocusArea::Terminal | FocusArea::DebugConsole) {
                        self.focus = FocusArea::Editor;
                    }
                } else {
                    self.panel_visible = true;
                }
            }
            "view.problems" => {
                self.panel_visible = true;
                self.panel_tab = PanelTab::Problems;
                if matches!(self.focus, FocusArea::Terminal | FocusArea::DebugConsole) {
                    self.focus = FocusArea::Editor;
                }
            }
            "view.output" => {
                self.panel_visible = true;
                self.panel_tab = PanelTab::Output;
                if matches!(self.focus, FocusArea::Terminal | FocusArea::DebugConsole) {
                    self.focus = FocusArea::Editor;
                }
            }
            "view.run_debug" => self.debug_open_sidebar(),
            "view.debug_console" => self.debug_open_console(),
            "debug.start" => self.debug_start(cx),
            "debug.stop" => self.debug_stop(cx),
            "debug.restart" => self.debug_restart(cx),
            "debug.step_over" => self.debug_step(debug::DebugStep::Over, cx),
            "debug.step_into" => self.debug_step(debug::DebugStep::Into, cx),
            "debug.step_out" => self.debug_step(debug::DebugStep::Out, cx),
            "debug.pause" => self.debug_pause(cx),
            "debug.toggle_breakpoint" => self.debug_toggle_breakpoint(cx),
            "debug.add_watch" => self.debug_add_watch_prompt(),
            "debug.open_launch" => self.debug_open_launch(),
            "terminal.toggle" => {
                if self.panel_visible && self.panel_tab == PanelTab::Terminal {
                    self.panel_visible = false;
                    if self.focus == FocusArea::Terminal {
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
            "view.explorer" => {
                self.sidebar = SidebarView::Explorer;
                self.sidebar_visible = true;
            }
            "view.source_control" => {
                self.sidebar = SidebarView::SourceControl;
                self.sidebar_visible = true;
                self.focus = FocusArea::Explorer;
                self.refresh_git(cx);
            }
            "view.search" => {
                self.sidebar = SidebarView::Search;
                self.sidebar_visible = true;
                self.focus = FocusArea::Search;
            }
            "view.extensions" => {
                self.sidebar = SidebarView::Extensions;
                self.sidebar_visible = true;
                self.focus = FocusArea::Explorer;
            }
            "go.definition" => self.lsp_goto_definition(cx),
            "go.symbol" => self.lsp_request_symbols(cx),
            "go.workspace_symbol" => self.lsp_open_workspace_symbols(cx),
            "go.references" => self.lsp_find_references(cx),
            "go.bracket" => self.goto_matching_bracket(),
            "editor.completion" => self.lsp_trigger_completion(cx),
            "editor.hover" => self.lsp_request_hover(cx),
            "editor.format" => self.lsp_format_document(cx),
            "editor.rename" => self.lsp_prepare_rename(cx),
            "editor.code_action" => self.lsp_code_actions(cx),
            "edit.duplicate_line_down" => self.duplicate_line(1),
            "edit.duplicate_line_up" => self.duplicate_line(-1),
            "edit.move_line_up" => self.move_line(-1),
            "edit.move_line_down" => self.move_line(1),
            "view.toggle_word_wrap" => self.toggle_word_wrap(),
            "view.next_problem" => self.goto_problem(1),
            "view.prev_problem" => self.goto_problem(-1),
            "editor.toggle_fold" => self.toggle_fold_at_cursor(),
            "editor.fold_all" => self.fold_all(),
            "editor.unfold_all" => self.unfold_all(),
            "editor.add_cursor_above" => self.add_cursor_vertical(-1),
            "editor.add_cursor_below" => self.add_cursor_vertical(1),
            "go.to_line" => self.open_input(InputPurpose::GoToLine, "Go to Line/Column", ""),
            "go.line_start" => self.editor_motion(crate::model::document::Motion::Home, false),
            "go.line_end" => self.editor_motion(crate::model::document::Motion::End, false),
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
                self.open_settings_view(cx);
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
                self.status_message = Some(format!("Unknown command: {id}"));
            }
        }
        cx.notify();
    }

    // ---- input prompts ----------------------------------------------------

    fn open_input(&mut self, purpose: InputPurpose, title: &str, value: &str) {
        self.overlay = Overlay::Input(InputState {
            title: title.to_string(),
            value: value.to_string(),
            purpose,
        });
        self.focus = FocusArea::Input;
    }

    fn submit_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Overlay::Input(state) = std::mem::replace(&mut self.overlay, Overlay::None) else {
            return;
        };
        let value = state.value.trim().to_string();
        self.focus = FocusArea::Editor;
        match state.purpose {
            InputPurpose::OpenFolder => {
                if value.is_empty() {
                    return;
                }
                let path = expand_home(&value);
                self.lsp_shutdown_all();
                match self.workspace.open(path.clone()) {
                    Ok(()) => {
                        self.sidebar = SidebarView::Explorer;
                        self.sidebar_visible = true;
                        self.status_message =
                            Some(format!("Opened folder {}", self.workspace.root_name));
                        self.find = FindState::default();
                        self.git_root = None;
                        self.git_status = GitStatus::default();
                        self.git_branches.clear();
                        self.scm_amend = false;
                        self.scm_more_open = false;
                        self.scm_message.clear();
                        self.reset_exthost_for_workspace();
                        self.reload_config();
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
                let path = expand_home(&value);
                let was_new = self
                    .active
                    .and_then(|i| self.docs.get(i))
                    .is_some_and(|o| o.doc.path.is_none());
                if let Some(open) = self.active_doc_mut() {
                    match open.doc.save_as(path.clone()) {
                        Ok(()) => {
                            open.untitled = None;
                            self.status_message = Some(format!("Saved {}", open.doc.name()));
                            if was_new {
                                self.workspace.reload();
                                self.workspace.reveal(&path);
                            }
                            self.on_saved_path(&path);
                            self.schedule_session_save();
                        }
                        Err(e) => {
                            self.status_message = Some(format!("Save failed: {e}"));
                        }
                    }
                }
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

    fn wrap_cols_for_viewport(&self) -> usize {
        let minimap_w = if self.settings.minimap { 70.0 } else { 0.0 };
        let available = (self.geom.vp_w - self.gutter_w - TEXT_PAD - 14.0 - minimap_w).max(40.0);
        ((available / self.char_w).floor() as usize).max(8)
    }

    /// Rebuild the active document's wrap/fold layout when the document
    /// version, viewport width, wrap setting, folds, or fold ranges changed.
    /// Also refreshes fold ranges and auto-unfolds any range hiding the cursor.
    pub fn refresh_active_wrap(&mut self) {
        let Some(idx) = self.active else { return };
        let line_count = self.docs[idx].doc.line_count();
        let version = self.docs[idx].doc.version;
        let too_large = line_count > crate::model::viewmap::MAX_WRAP_LINES;
        if self.docs[idx].fold_ranges_version != Some(version) {
            let ranges = if too_large {
                Vec::new()
            } else {
                crate::model::viewmap::detect_folds(&self.docs[idx].doc)
            };
            self.docs[idx].fold_ranges = ranges;
            self.docs[idx].fold_ranges_version = Some(version);
            let ranges_snapshot = self.docs[idx].fold_ranges.clone();
            self.docs[idx]
                .folds
                .retain(|s| ranges_snapshot.iter().any(|(rs, re)| rs == s && re > rs));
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
                        .iter()
                        .any(|(rs, re)| rs == s && *rs < cursor_line && cursor_line <= *re)
                })
                .collect();
            for s in hidden {
                open.folds.remove(&s);
            }
        }
        let enabled = !too_large
            && (self.settings.word_wrap
                || !self.docs[idx].folds.is_empty()
                || !self.docs[idx].fold_ranges.is_empty());
        if !enabled {
            if self.docs[idx].wrap.is_some() {
                self.docs[idx].wrap = None;
                self.docs[idx].wrap_key = None;
            }
            return;
        }
        let cols = if self.settings.word_wrap {
            self.wrap_cols_for_viewport()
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
        let layout = crate::model::viewmap::WrapLayout::build(
            &self.docs[idx].doc,
            cols,
            &self.docs[idx].fold_ranges,
            &self.docs[idx].folds,
        );
        self.docs[idx].wrap = Some(layout);
        self.docs[idx].wrap_key = Some(key);
    }

    /// Whether a foldable range starts on logical line `line`.
    pub fn foldable_at_line(&self, line: usize) -> bool {
        self.active_doc()
            .map(|o| o.fold_ranges.iter().any(|(s, e)| *s == line && e > s))
            .unwrap_or(false)
    }

    /// Fold or unfold the range starting on `line` (if any).
    pub fn toggle_fold_at(&mut self, line: usize) {
        self.refresh_active_wrap();
        let Some(idx) = self.active else { return };
        let has_range = self.docs[idx]
            .fold_ranges
            .iter()
            .any(|(s, e)| *s == line && e > s);
        if !has_range {
            self.status_message = Some("No foldable range on this line".into());
            return;
        }
        if !self.docs[idx].folds.remove(&line) {
            self.docs[idx].folds.insert(line);
        }
        self.docs[idx].wrap_key = None;
        self.refresh_active_wrap();
        self.ensure_cursor_visible();
        self.clamp_scroll();
    }

    pub fn toggle_fold_at_cursor(&mut self) {
        let line = self
            .active_doc()
            .map(|o| o.doc.cursor().line)
            .unwrap_or(0);
        self.toggle_fold_at(line);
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
        self.docs[idx].wrap_key = None;
        self.refresh_active_wrap();
        self.ensure_cursor_visible();
        self.clamp_scroll();
        self.status_message = Some(format!("Folded {added} region(s)"));
    }

    pub fn unfold_all(&mut self) {
        self.refresh_active_wrap();
        let Some(idx) = self.active else { return };
        let removed = self.docs[idx].folds.len();
        self.docs[idx].folds.clear();
        self.docs[idx].wrap_key = None;
        self.refresh_active_wrap();
        self.clamp_scroll();
        self.status_message = Some(format!("Unfolded {removed} region(s)"));
    }

    /// Toggle soft word wrap at runtime (Alt+Z / View: Toggle Word Wrap).
    pub fn toggle_word_wrap(&mut self) {
        self.settings.word_wrap = !self.settings.word_wrap;
        if let Some(idx) = self.active {
            self.docs[idx].wrap_key = None;
        }
        self.refresh_active_wrap();
        self.clamp_scroll();
        self.ensure_cursor_visible();
        self.status_message = Some(format!(
            "Word Wrap: {}",
            if self.settings.word_wrap { "On" } else { "Off" }
        ));
    }

    /// Jump the cursor to the bracket matching the one at/just before it.
    pub fn goto_matching_bracket(&mut self) {
        let Some((open_pos, close_pos)) = self.active_doc().and_then(|o| o.doc.matching_bracket())
        else {
            self.status_message = Some("No matching bracket".into());
            return;
        };
        let Some(open) = self.active_doc_mut() else { return };
        let cursor = open.doc.cursor();
        let after_close = cursor.line == close_pos.line && cursor.col == close_pos.col + 1;
        let target = if cursor == close_pos || after_close {
            open_pos
        } else {
            close_pos
        };
        open.doc.set_cursor(target, false);
        self.ensure_cursor_visible();
    }

    /// Duplicate the current line (or selected lines) below (`delta > 0`) or
    /// above (`delta < 0`). The cursor moves onto the duplicated copy.
    pub fn duplicate_line(&mut self, delta: isize) {
        let Some(open) = self.active_doc_mut() else { return };
        let line_count = open.doc.line_count();
        if line_count == 0 {
            return;
        }
        let sel = open.doc.selection;
        let (first, last, n) = match open.doc.selected_range() {
            Some((a, b)) => {
                let mut last = b.line.min(line_count - 1);
                if b.col == 0 && b.line > a.line {
                    last = last.saturating_sub(1);
                }
                let first = a.line.min(last);
                (first, last, last - first + 1)
            }
            None => {
                let line = open.doc.cursor().line.min(line_count - 1);
                (line, line, 1usize)
            }
        };
        let block = open.doc.slice(
            Position::new(first, 0),
            Position::new(last, open.doc.line_len(last)),
        );
        let (insert_at, change) = if delta >= 0 {
            (
                Position::new(last, open.doc.line_len(last)),
                format!("\n{block}"),
            )
        } else {
            (
                Position::new(first, 0),
                format!("{block}\n"),
            )
        };
        open.doc.apply_edit(insert_at, insert_at, &change);
        if sel.is_empty() {
            let cursor = sel.cursor;
            let new_line = if delta >= 0 {
                (cursor.line + n).min(open.doc.line_count().saturating_sub(1))
            } else {
                cursor.line.min(open.doc.line_count().saturating_sub(1))
            };
            open.doc.set_cursor(Position::new(new_line, cursor.col), false);
        } else if delta >= 0 {
            let anchor = Position::new(sel.anchor.line + n, sel.anchor.col);
            let cursor = Position::new(sel.cursor.line + n, sel.cursor.col);
            open.doc.set_selection(anchor, cursor);
        } else {
            // The duplicated copy occupies the original block's line indices.
            open.doc.set_selection(sel.anchor, sel.cursor);
        }
        self.ensure_cursor_visible();
    }

    /// Move the current line (or selected lines) up (`delta < 0`) or down
    /// (`delta > 0`) by one line, keeping the selection on the moved block.
    pub fn move_line(&mut self, delta: isize) {
        if delta == 0 {
            return;
        }
        let Some(open) = self.active_doc_mut() else { return };
        let line_count = open.doc.line_count();
        if line_count == 0 {
            return;
        }
        let sel = open.doc.selection;
        let (first, last) = match open.doc.selected_range() {
            Some((a, b)) => {
                let mut last = b.line.min(line_count - 1);
                if b.col == 0 && b.line > a.line {
                    last = last.saturating_sub(1);
                }
                (a.line.min(last), last)
            }
            None => {
                let line = open.doc.cursor().line.min(line_count - 1);
                (line, line)
            }
        };
        if delta < 0 && first == 0 {
            return;
        }
        if delta > 0 && last + 1 >= line_count {
            return;
        }
        let block = open.doc.slice(
            Position::new(first, 0),
            Position::new(last, open.doc.line_len(last)),
        );
        if delta < 0 {
            let prev = open.doc.line(first - 1).into_owned();
            let start = Position::new(first - 1, 0);
            let end = Position::new(last, open.doc.line_len(last));
            open.doc.apply_edit(start, end, &format!("{block}\n{prev}"));
        } else {
            let next = open.doc.line(last + 1).into_owned();
            let start = Position::new(first, 0);
            let end = Position::new(last + 1, open.doc.line_len(last + 1));
            open.doc.apply_edit(start, end, &format!("{next}\n{block}"));
        }
        let shift = |p: Position| -> Position {
            if delta < 0 {
                Position::new(p.line.saturating_sub(1), p.col)
            } else {
                Position::new(p.line + 1, p.col)
            }
        };
        if sel.is_empty() {
            open.doc.set_cursor(shift(sel.cursor), false);
        } else {
            open.doc.set_selection(shift(sel.anchor), shift(sel.cursor));
        }
        self.ensure_cursor_visible();
    }

    /// Jump to the next (`delta > 0`) or previous (`delta < 0`) diagnostic
    /// across the workspace, sorted by file and position and wrapping around.
    pub fn goto_problem(&mut self, delta: isize) {
        let mut problems: Vec<(PathBuf, usize, usize, String)> = Vec::new();
        for (path, list) in &self.diagnostics {
            for d in list {
                problems.push((
                    path.clone(),
                    d.range.start.line as usize,
                    d.range.start.character as usize,
                    d.message.clone(),
                ));
            }
        }
        if problems.is_empty() {
            self.status_message = Some("No problems found".into());
            return;
        }
        problems.sort_by(|a, b| {
            Self::diag_key(&a.0)
                .cmp(&Self::diag_key(&b.0))
                .then_with(|| (a.1, a.2).cmp(&(b.1, b.2)))
        });
        let len = problems.len();
        let (cur_key, cur_line, cur_utf16) = match self.active_doc() {
            Some(open) => {
                let key = open.doc.path.as_ref().map(|p| Self::diag_key(p));
                let cursor = open.doc.cursor();
                let line = cursor.line.min(open.doc.line_count().saturating_sub(1));
                let text = open.doc.line(line).into_owned();
                (
                    key,
                    line,
                    crate::model::document::utf16_col(&text, cursor.col) as usize,
                )
            }
            None => (None, 0, 0),
        };
        let index = if let Some(cur_key) = cur_key {
            if delta >= 0 {
                problems
                    .iter()
                    .position(|p| {
                        (Self::diag_key(&p.0), p.1, p.2) > (cur_key.clone(), cur_line, cur_utf16)
                    })
                    .unwrap_or(0)
            } else {
                problems
                    .iter()
                    .rposition(|p| {
                        (Self::diag_key(&p.0), p.1, p.2) < (cur_key.clone(), cur_line, cur_utf16)
                    })
                    .unwrap_or(len - 1)
            }
        } else if delta >= 0 {
            0
        } else {
            len - 1
        };
        let (path, line, utf16_col, message) = problems[index].clone();
        self.load_file(&path);
        if let Some(idx) = self.active {
            let line_count = self.docs[idx].doc.line_count();
            let line = line.min(line_count.saturating_sub(1));
            let line_text = self.docs[idx].doc.line(line).into_owned();
            let col =
                crate::model::document::char_col_from_utf16(&line_text, utf16_col as u32);
            self.docs[idx]
                .doc
                .set_cursor(Position::new(line, col), false);
            self.docs[idx].scroll_y =
                (line as f32 * LINE_H - self.geom.vp_h * 0.35).max(0.0);
            self.clamp_scroll();
            self.ensure_cursor_visible();
            self.status_message = Some(format!(
                "Problem {}/{}: {}",
                index + 1,
                len,
                message
            ));
        }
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

    /// Add a cursor one line above (`delta < 0`) or below (`delta > 0`) the
    /// outermost existing cursor, matching its column where possible.
    pub fn add_cursor_vertical(&mut self, delta: isize) {
        let Some(open) = self.active_doc_mut() else { return };
        let primary = open.doc.cursor();
        open.doc.set_cursor(primary, false);
        let line_count = open.doc.line_count();
        let mut cursors: Vec<Position> = vec![primary];
        for &p in &open.extra_cursors {
            if p != primary && !cursors.contains(&p) {
                cursors.push(p);
            }
        }
        let (from_line, new_line) = if delta > 0 {
            let low = cursors.iter().map(|p| p.line).max().unwrap_or(0);
            (low, low + 1)
        } else {
            let high = cursors.iter().map(|p| p.line).min().unwrap_or(0);
            (high, high.saturating_sub(1))
        };
        if new_line == from_line || new_line >= line_count {
            return;
        }
        let from_pos = cursors
            .iter()
            .find(|p| p.line == from_line)
            .copied()
            .unwrap_or(primary);
        let new_line_len = open.doc.line_len(new_line);
        let pos = Position::new(new_line, from_pos.col.min(new_line_len));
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

    pub fn language_of(&self, path: &Path) -> Language {
        Language::from_path(path)
    }

    pub fn title_text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(idx) = self.active {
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

    // ---- settings / keymap -------------------------------------------------

    pub fn key_context(&self) -> KeyContext {
        KeyContext {
            editor_text_focus: self.focus == FocusArea::Editor,
            find_input_focus: self.focus == FocusArea::Find,
            search_focus: self.focus == FocusArea::Search,
            explorer_focus: self.focus == FocusArea::Explorer,
            palette_focus: self.focus == FocusArea::Palette,
            terminal_focus: self.focus == FocusArea::Terminal,
            ..Default::default()
        }
    }

    /// Reload settings and keybindings from disk.
    pub fn reload_config(&mut self) {
        self.lsp_shutdown_all();
        let (settings, mut warnings) =
            Settings::load(&self.config_dir, self.workspace.root.as_deref());
        let mut keymap = Keymap::with_defaults();
        let user_keys = user_keybindings_path(&self.config_dir);
        warnings.extend(keymap.load_user(&user_keys));
        self.settings = settings;
        self.keymap = keymap;
        self.apply_theme_state();
        self.refresh_launch_configs();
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
        if path == user_settings
            || path == user_keys
            || Some(path.to_path_buf()) == ws_settings
            || Some(path.to_path_buf()) == bucode_settings
        {
            self.reload_config();
        }
        if path.file_name().is_some_and(|n| n == "launch.json")
            && path.parent().and_then(|p| p.file_name()).is_some_and(|n| n == ".vscode")
        {
            self.refresh_launch_configs();
        }
    }

    // ---- session -----------------------------------------------------------

    pub fn sidebar_name(view: SidebarView) -> &'static str {
        match view {
            SidebarView::Explorer => "Explorer",
            SidebarView::Search => "Search",
            SidebarView::SourceControl => "SourceControl",
            SidebarView::RunDebug => "RunDebug",
            SidebarView::Extensions => "Extensions",
            SidebarView::Settings => "Settings",
        }
    }

    fn sidebar_from_name(name: &str) -> SidebarView {
        match name {
            "Search" => SidebarView::Search,
            "SourceControl" => SidebarView::SourceControl,
            "RunDebug" | "Run and Debug" => SidebarView::RunDebug,
            "Extensions" => SidebarView::Extensions,
            "Settings" => SidebarView::Settings,
            _ => SidebarView::Explorer,
        }
    }

    pub fn schedule_session_save(&mut self) {
        self.session_dirty = true;
    }

    fn build_session_state(&self, root: Option<&Path>) -> SessionState {
        let mut files = Vec::with_capacity(self.docs.len());
        for open in &self.docs {
            let cursor = open.doc.selection.cursor;
            let anchor = open.doc.selection.anchor;
            let path = open.doc.path.as_ref().map(|p| {
                let rel = root.and_then(|r| p.strip_prefix(r).ok());
                rel.unwrap_or(p).to_string_lossy().into_owned()
            });
            let text = if open.doc.path.is_none() {
                Some(open.doc.text())
            } else {
                None
            };
            files.push(SessionFile {
                path,
                untitled: open.untitled.clone(),
                text,
                cursor_line: cursor.line,
                cursor_col: cursor.col,
                anchor_line: anchor.line,
                anchor_col: anchor.col,
                scroll_x: open.scroll_x,
                scroll_y: open.scroll_y,
            });
        }
        SessionState {
            version: 1,
            files,
            active: self.active,
            sidebar: Some(Self::sidebar_name(self.sidebar).to_string()),
            sidebar_visible: self.sidebar_visible,
            panel: Some(self.panel_tab.name().to_string()),
            panel_visible: self.panel_visible,
        }
    }

    fn restore_session(&mut self) {
        let root = self.workspace.root.clone();
        let Some(state) = load_session(&self.config_dir, root.as_deref()) else {
            return;
        };
        let root_dir = root.clone().unwrap_or_default();
        let mut docs: Vec<OpenDoc> = Vec::new();
        for file in state.files {
            let mut open = if let Some(p) = &file.path {
                let path = if Path::new(p).is_absolute() {
                    PathBuf::from(p)
                } else {
                    root_dir.join(p)
                };
                match TextDocument::open(&path) {
                    Ok(doc) => {
                        let max_line_cols = compute_max_line_cols(&doc);
                        Some(OpenDoc {
                            doc,
                            scroll_x: file.scroll_x,
                            scroll_y: file.scroll_y,
                            untitled: None,
                            max_line_cols,
                            minimap: None,
                            wrap: None,
                            wrap_key: None,
                            fold_ranges: Vec::new(),
                            fold_ranges_version: None,
                            folds: HashSet::new(),
                            extra_cursors: Vec::new(),
                        })
                    }
                    Err(_) => None,
                }
            } else if let Some(name) = file.untitled {
                let text = file.text.unwrap_or_default();
                let mut doc = TextDocument::from_text(None, &text);
                if !text.is_empty() {
                    doc.dirty = true;
                }
                if let Some(num) = name
                    .strip_prefix("Untitled-")
                    .and_then(|n| n.parse::<usize>().ok())
                {
                    self.untitled_counter = self.untitled_counter.max(num);
                }
                let max_line_cols = compute_max_line_cols(&doc);
                Some(OpenDoc {
                    doc,
                    scroll_x: file.scroll_x,
                    scroll_y: file.scroll_y,
                    untitled: Some(name),
                    max_line_cols,
                    minimap: None,
                    wrap: None,
                    wrap_key: None,
                    fold_ranges: Vec::new(),
                    fold_ranges_version: None,
                    folds: HashSet::new(),
                    extra_cursors: Vec::new(),
                })
            } else {
                None
            };
            if let Some(open) = open.as_mut() {
                open.doc.set_selection(
                    Position::new(file.anchor_line, file.anchor_col),
                    Position::new(file.cursor_line, file.cursor_col),
                );
            }
            if let Some(open) = open {
                docs.push(open);
            }
        }
        if !docs.is_empty() {
            let active = state.active.unwrap_or(0).min(docs.len() - 1);
            self.docs = docs;
            self.active = Some(active);
        }
        if let Some(sb) = state.sidebar {
            self.sidebar = Self::sidebar_from_name(&sb);
        }
        self.sidebar_visible = state.sidebar_visible;
        if let Some(panel) = state.panel {
            self.panel_tab = PanelTab::from_name(&panel);
        }
        self.panel_visible = state.panel_visible;
        self.focus = FocusArea::Editor;
    }

    /// Flush the session synchronously (tests, shutdown).
    pub fn save_session_now(&mut self) {
        self.session_dirty = false;
        let root = self.workspace.root.clone();
        let state = self.build_session_state(root.as_deref());
        if let Some(json) = encode_session(&state) {
            let path = session_path(&self.config_dir, root.as_deref());
            let _ = self.session_saver.flush(&path, &json);
        }
    }

    /// Auto-save support: `files.autoSave: afterDelay` schedules a timer per
    /// dirty buffer when its version changes; `onFocusChange` saves dirty
    /// buffers when focus leaves the editor.
    fn autosave_after_render(&mut self, cx: &mut Context<Self>) {
        match self.settings.auto_save.as_str() {
            "afterDelay" => {
                let delay_ms = self.settings.auto_save_delay_ms.max(100);
                let mut to_schedule: Vec<(PathBuf, u64)> = Vec::new();
                for open in &self.docs {
                    let Some(path) = open.doc.path.clone() else {
                        continue;
                    };
                    if !open.doc.dirty {
                        self.autosave_seen.remove(&path);
                        continue;
                    }
                    let version = open.doc.version;
                    if self.autosave_seen.get(&path) == Some(&version) {
                        continue;
                    }
                    self.autosave_seen.insert(path.clone(), version);
                    to_schedule.push((path, version));
                }
                for (path, version) in to_schedule {
                    let sender = cx.ui_sender();
                    let weak = cx.weak_entity();
                    let target = path.clone();
                    let _ = std::thread::Builder::new()
                        .name("bucode-autosave".into())
                        .spawn(move || {
                            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                            sender.send(move |app| {
                                weak.update(app, |wb, cx| {
                                    if wb.settings.auto_save != "afterDelay" {
                                        return;
                                    }
                                    if wb.autosave_seen.get(&target) != Some(&version) {
                                        // A newer edit scheduled its own timer.
                                        return;
                                    }
                                    if let Some(idx) = wb
                                        .docs
                                        .iter()
                                        .position(|o| o.doc.path.as_ref() == Some(&target))
                                    {
                                        if wb.docs[idx].doc.dirty
                                            && wb.docs[idx].doc.version == version
                                        {
                                            wb.autosave_seen.remove(&target);
                                            wb.save_doc(idx);
                                            cx.notify();
                                        }
                                    }
                                });
                            });
                        });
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
                        self.save_doc(idx);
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
            self.watcher = None;
            self.watcher_root = None;
            return;
        };
        if self.watcher_root.as_deref() == Some(root.as_path()) {
            return;
        }
        self.watcher = None;
        self.watcher_generation += 1;
        let generation = self.watcher_generation;
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let callback: WatchCallback = Arc::new(move |paths| {
            let sender = sender.clone();
            sender.send(move |app| {
                weak.update(app, |wb, cx| {
                    wb.on_watch_event(generation, paths, cx);
                    cx.notify();
                });
            });
        });
        self.watcher_root = Some(root.clone());
        match FileWatcher::start(&root, callback) {
            Ok(watcher) => self.watcher = Some(watcher),
            Err(e) => {
                self.watcher = None;
                self.push_output(format!("File watcher failed for {}: {e}", root.display()));
            }
        }
    }

    fn on_watch_event(&mut self, generation: u64, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if generation != self.watcher_generation {
            return;
        }
        let Some(root) = self.workspace.root.clone() else {
            return;
        };
        let mut touched_tree = false;
        let mut settings_touched = false;
        let mut extension_state_touched = false;
        let mut launch_touched = false;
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
                if rel == Path::new(".vscode/launch.json") {
                    launch_touched = true;
                }
            }
        }
        if touched_tree {
            self.workspace.reload();
        }
        if extension_state_touched {
            self.reset_exthost_for_workspace();
        }
        if launch_touched {
            self.refresh_launch_configs();
        }
        if settings_touched {
            let (fresh, _) = Settings::load(&self.config_dir, Some(&root));
            if fresh != self.settings {
                self.reload_config();
            }
        }
        // Open documents changed on disk: reload clean ones, warn on dirty ones.
        for idx in 0..self.docs.len() {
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
        let Some(root) = self.workspace.root.clone() else {
            return;
        };
        let state = self.build_session_state(Some(&root));
        if let Some(json) = encode_session(&state) {
            self.session_saver
                .schedule(session_path(&self.config_dir, Some(&root)), json);
        }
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

fn expand_home(value: &str) -> PathBuf {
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
    fn update_resize(&mut self, x: f32, y: f32) {
        match self.resize_drag {
            Some(ResizeDrag::Sidebar) => {
                let max = (self.geom.win_w * 0.55).max(260.0);
                self.sidebar_w = (x - ACTIVITY_W).clamp(160.0, max);
                self.schedule_session_save();
            }
            Some(ResizeDrag::Panel) => {
                let max = (self.geom.win_h - TITLE_H - TAB_H - STATUS_H - 120.0).max(120.0);
                let proposed = self.geom.win_h - STATUS_H - y;
                self.panel_h = proposed.clamp(100.0, max);
                self.schedule_session_save();
            }
            None => {}
        }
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
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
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
        self.flush_session_if_dirty();
        self.lsp_sync_changes();
        self.ensure_lsp_services(cx);
        self.ensure_watcher(cx);
        self.ensure_git_status(cx);
        self.ensure_exthost(cx);
        self.sync_exthost_documents();
        self.autosave_after_render(cx);
        let sidebar_w = if self.sidebar_visible { self.sidebar_w } else { 0.0 };
        let resizer_w = if self.sidebar_visible { 4.0 } else { 0.0 };
        let vp_x = ACTIVITY_W + sidebar_w + resizer_w;
        let breadcrumb_h = if self.settings.breadcrumbs {
            BREADCRUMB_H
        } else {
            0.0
        };
        let debug_bar_h = if self.debug.is_active() {
            DEBUG_TOOLBAR_H
        } else {
            0.0
        };
        let vp_y = TITLE_H + TAB_H + breadcrumb_h + debug_bar_h;
        let panel_h = if self.panel_visible { self.panel_h } else { 0.0 };
        let panel_resizer_h = if self.panel_visible { 4.0 } else { 0.0 };
        self.geom = Geom {
            vp_x,
            vp_y,
            vp_w: (win_w - vp_x).max(100.0),
            vp_h: (win_h - vp_y - STATUS_H - panel_h - panel_resizer_h).max(80.0),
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
                    if !self.char_measured || (cw - self.char_w).abs() > 0.005 {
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
        let title = self.title_text();
        window.set_window_title(&title);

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

        let mut main = div().class("main").child(self.render_activity(cx));
        if self.sidebar_visible {
            main = main
                .child(self.render_sidebar(cx))
                .child(self.render_sidebar_resizer(cx));
        }
        main = main.child(self.render_editor_col(window, cx));

        let rendered_theme = self.rendered_color_theme().clone();
        let theme_css = self.rendered_theme_css();
        let app_class = format!(
            "app theme-{} color-theme-{}",
            rendered_theme.kind.css_class(),
            rendered_theme.slug()
        );
        let mut root = body()
            .id("app")
            .class(app_class)
            .style(theme_css)
            .child(style().child(CSS))
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                if this.resize_drag.is_some() {
                    this.update_resize(e.position.x.0, e.position.y.0);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.resize_drag.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, window, cx| {
                this.handle_key(e, window, cx);
            }))
            .child(self.render_titlebar(cx))
            .child(main)
            .child(self.render_statusbar(cx));

        if let Some(layer) = self.render_menu_layer(cx) {
            root = root.child(layer);
        }
        if let Some(layer) = self.render_breakpoint_menu_layer(cx) {
            root = root.child(layer);
        }
        if matches!(self.overlay, Overlay::None) {
            if let Some(prompt) = self.ext_prompt_queue.pop_front() {
                self.show_ext_prompt(prompt);
            }
        }
        if let Some(layer) = self.render_overlay(cx) {
            root = root.child(layer);
        }
        root
    }
}

impl Drop for Workbench {
    fn drop(&mut self) {
        if let Some(host) = &self.exthost {
            host.shutdown();
        }
        self.lsp_shutdown_all();
        if let Some(client) = &self.debug_client {
            client.shutdown();
        }
        if let Some(view) = &self.terminal {
            if let Some(session) = &view.session {
                session.kill();
            }
        }
    }
}
