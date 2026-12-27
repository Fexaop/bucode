//! Workbench side of the debugger: launch configuration selection, DAP
//! session lifecycle, breakpoints, call stack/variables, debug toolbar and
//! Debug Console output.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use blenderui::prelude::*;
use serde_json::{Value, json};

use crate::model::debug::{
    BreakpointStore, WatchEntry, normalize_debug_path, parse_evaluate_result, strip_ansi,
};
use crate::model::document::Position;
use crate::model::launch::{
    LaunchConfig, infer_adapter_command, launch_arguments, load_launch_configs,
    substitute_launch_vars,
};
use crate::services::dap::{DapCallback, DapClient, DapEvent, DapSpec};

use super::{FocusArea, InputPurpose, PaletteMode, PanelTab, SidebarView, Workbench};

const MAX_DEBUG_OUTPUT: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugStatus {
    Idle,
    Starting,
    Running,
    Paused,
    Terminated,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapThread {
    pub id: i64,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapStackFrame {
    pub id: i64,
    pub name: String,
    pub source: Option<PathBuf>,
    /// 0-based line.
    pub line: usize,
    pub column: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapScope {
    pub name: String,
    pub variables_reference: i64,
    pub expensive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapVariable {
    pub name: String,
    pub value: String,
    pub kind: Option<String>,
    pub variables_reference: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DapPending {
    Ignore,
    Initialize,
    Launch,
    ConfigurationDone,
    StackTrace,
    Scopes,
    Variables(i64),
    Threads,
    Evaluate,
    EvaluateConsole,
    EvaluateWatch(usize),
    Continue,
    Next,
    StepIn,
    StepOut,
    Pause,
}

pub struct DebugState {
    pub configs: Vec<LaunchConfig>,
    pub config_error: Option<String>,
    pub selected: usize,
    pub status: DebugStatus,
    pub session_name: Option<String>,
    pub session_type: Option<String>,
    pub no_debug: bool,
    pub stop_reason: Option<String>,
    pub active_thread: Option<i64>,
    pub threads: Vec<DapThread>,
    pub stack: Vec<DapStackFrame>,
    pub selected_frame: Option<i64>,
    pub scopes: Vec<DapScope>,
    pub variables: HashMap<i64, Vec<DapVariable>>,
    pub output: Vec<String>,
    /// Breakpoints with enabled/verified state, kept across sessions.
    pub breakpoints: BreakpointStore,
    /// Watch expressions and their last evaluated values.
    pub watch: Vec<WatchEntry>,
    /// Debug Console REPL input buffer.
    pub console_input: String,
    pub show_watch: bool,
    /// Last active-session snapshot sent to the extension host (sync cache).
    pub exthost_session_sent: Option<Value>,
    /// Last breakpoint snapshot sent to the extension host (sync cache).
    pub exthost_breakpoints_sent: Option<Value>,
    client: Option<DapClient>,
    generation: u64,
    pending: HashMap<i64, DapPending>,
    pending_breakpoints: HashMap<i64, PathBuf>,
    initialized_sent: bool,
    launch_sent: bool,
    config_done_sent: bool,
    pub supports_config_done: bool,
}

impl Default for DebugState {
    fn default() -> Self {
        Self {
            configs: Vec::new(),
            config_error: None,
            selected: 0,
            status: DebugStatus::Idle,
            session_name: None,
            session_type: None,
            no_debug: false,
            stop_reason: None,
            active_thread: None,
            threads: Vec::new(),
            stack: Vec::new(),
            selected_frame: None,
            scopes: Vec::new(),
            variables: HashMap::new(),
            output: Vec::new(),
            breakpoints: BreakpointStore::default(),
            watch: Vec::new(),
            console_input: String::new(),
            show_watch: true,
            client: None,
            generation: 0,
            pending: HashMap::new(),
            pending_breakpoints: HashMap::new(),
            initialized_sent: false,
            launch_sent: false,
            config_done_sent: false,
            supports_config_done: false,
            exthost_session_sent: None,
            exthost_breakpoints_sent: None,
        }
    }
}

impl DebugState {
    pub(crate) fn shutdown(&mut self) {
        if let Some(client) = self.client.take() {
            client.shutdown();
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.status,
            DebugStatus::Starting | DebugStatus::Running | DebugStatus::Paused
        )
    }

    /// Monotonic counter for the current/last debug session; stable while a
    /// session is active and used as the extension-host session id.
    pub(crate) fn session_generation(&self) -> u64 {
        self.generation
    }

    /// True once the adapter was configured and accepts live breakpoint
    /// updates (`setBreakpoints`).
    pub(crate) fn breakpoints_ready(&self) -> bool {
        self.config_done_sent
    }

    pub fn is_paused(&self) -> bool {
        self.status == DebugStatus::Paused
    }

    pub fn is_stopped(&self) -> bool {
        self.status == DebugStatus::Paused
    }

    pub fn is_running(&self) -> bool {
        self.status == DebugStatus::Running
    }

    pub fn has_console(&self) -> bool {
        self.is_active() || self.session_name.is_some() || !self.output.is_empty()
    }

    pub fn config(&self) -> Option<&LaunchConfig> {
        self.configs.get(self.selected)
    }

    pub fn has_breakpoint(&self, path: &Path, line: usize) -> bool {
        self.breakpoints.state_for(path, line).is_some()
    }

    pub fn breakpoint_count(&self) -> usize {
        self.breakpoints.len()
    }

    pub fn current_frame(&self) -> Option<&DapStackFrame> {
        let id = self.selected_frame?;
        self.stack.iter().find(|f| f.id == id).or_else(|| self.stack.first())
    }

    pub fn paused_location(&self) -> Option<(PathBuf, usize)> {
        if self.status != DebugStatus::Paused {
            return None;
        }
        let frame = self.current_frame()?;
        Some((frame.source.clone()?, frame.line))
    }

    pub fn status_text(&self) -> String {
        match self.status {
            DebugStatus::Idle => "Debug".to_string(),
            DebugStatus::Starting => "Debug: Starting".to_string(),
            DebugStatus::Running => "Debug: Running".to_string(),
            DebugStatus::Paused => match self.stop_reason.as_deref() {
                Some(reason) if !reason.is_empty() => format!("Debug: Paused on {reason}"),
                _ => "Debug: Paused".to_string(),
            },
            DebugStatus::Terminated => "Debug: Ended".to_string(),
        }
    }

    pub fn execution_location(&self, path: &Path) -> Option<usize> {
        if self.status != DebugStatus::Paused {
            return None;
        }
        let frame = self.current_frame()?;
        let src = frame.source.as_ref()?;
        if src == path || normalize_debug_path(src) == normalize_debug_path(path) {
            Some(frame.line)
        } else {
            None
        }
    }

    pub fn add_watch(&mut self, expression: &str) -> bool {
        let expression = expression.trim();
        if expression.is_empty() || self.watch.iter().any(|w| w.expression == expression) {
            return false;
        }
        self.watch.push(WatchEntry {
            expression: expression.to_string(),
            value: None,
            error: false,
        });
        true
    }

    pub fn remove_watch(&mut self, index: usize) -> bool {
        if index < self.watch.len() {
            self.watch.remove(index);
            true
        } else {
            false
        }
    }

    pub fn reset_watch_results(&mut self) {
        for entry in &mut self.watch {
            entry.value = None;
            entry.error = false;
        }
    }

    fn push_output(&mut self, text: &str) {
        let clean = strip_ansi(text).replace('\r', "");
        for line in clean.split('\n') {
            if line.is_empty() && clean.ends_with('\n') {
                continue;
            }
            self.output.push(line.to_string());
        }
        if self.output.len() > MAX_DEBUG_OUTPUT {
            let drop = self.output.len() - MAX_DEBUG_OUTPUT;
            self.output.drain(..drop);
        }
    }

    fn clear_frames(&mut self) {
        self.stack.clear();
        self.selected_frame = None;
        self.scopes.clear();
        self.variables.clear();
        self.reset_watch_results();
    }

    fn clear_session(&mut self) {
        self.stack.clear();
        self.selected_frame = None;
        self.scopes.clear();
        self.variables.clear();
        self.threads.clear();
        self.pending.clear();
        self.pending_breakpoints.clear();
        self.active_thread = None;
        self.stop_reason = None;
        self.console_input.clear();
        self.initialized_sent = false;
        self.launch_sent = false;
        self.config_done_sent = false;
        self.supports_config_done = false;
        self.reset_watch_results();
    }
}

impl Workbench {
    pub(crate) fn refresh_launch_configs(&mut self) {
        let Some(root) = self.workspace.root.clone() else {
            self.debug.configs.clear();
            self.debug.config_error = None;
            if self.debug.selected >= self.debug.configs.len() {
                self.debug.selected = 0;
            }
            return;
        };
        let previous = self.debug.config().map(|c| c.name.clone());
        let (configs, error) = load_launch_configs(&root);
        self.debug.configs = configs;
        self.debug.config_error = error;
        if let Some(name) = previous {
            if let Some(idx) = self.debug.configs.iter().position(|c| c.name == name) {
                self.debug.selected = idx;
                return;
            }
        }
        if self.debug.selected >= self.debug.configs.len() {
            self.debug.selected = self.debug.configs.len().saturating_sub(1);
        }
    }

    pub fn reload_debug_configs(&mut self) {
        self.refresh_launch_configs();
    }

    pub fn debug_toggle_breakpoint_at_cursor(&mut self, cx: &mut Context<Self>) {
        let Some(idx) = self.active else {
            return;
        };
        let line = self.docs[idx].doc.cursor().line;
        self.debug_toggle_breakpoint_for_line(idx, line, cx);
    }

    pub(crate) fn debug_toggle_breakpoint_for_line(
        &mut self,
        doc_idx: usize,
        line: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(open) = self.docs.get(doc_idx) else {
            return;
        };
        let Some(path) = open.doc.path.clone().map(|p| p.canonicalize().unwrap_or(p)) else {
            self.status_message = Some("Cannot set a breakpoint in an untitled buffer".into());
            cx.notify();
            return;
        };
        self.debug_toggle_breakpoint_at(&path, line, cx);
    }

    pub(crate) fn debug_toggle_breakpoint_at(
        &mut self,
        path: &Path,
        line: usize,
        _cx: &mut Context<Self>,
    ) {
        let path = normalize_debug_path(path);
        let added = self.debug.breakpoints.toggle(&path, line);
        self.status_message = Some(if added {
            format!("Breakpoint added at line {}", line + 1)
        } else {
            format!("Breakpoint removed at line {}", line + 1)
        });
        if self.debug.is_active() && self.debug.client.is_some() {
            self.debug_send_breakpoints_for(&path);
        }
    }

    pub(crate) fn debug_toggle_breakpoint_enabled(
        &mut self,
        path: &Path,
        line: usize,
        _cx: &mut Context<Self>,
    ) {
        let path = normalize_debug_path(path);
        let Some(current) = self.debug.breakpoints.state_for(&path, line) else {
            return;
        };
        if self.debug.breakpoints.set_enabled(&path, line, !current) {
            self.status_message = Some(if current {
                format!("Breakpoint disabled at line {}", line + 1)
            } else {
                format!("Breakpoint enabled at line {}", line + 1)
            });
            if self.debug.is_active() && self.debug.client.is_some() {
                self.debug_send_breakpoints_for(&path);
            }
        }
    }

    pub(crate) fn debug_send_breakpoints_for(&mut self, path: &Path) {
        let Some(client) = self.debug.client.clone() else {
            return;
        };
        let path = normalize_debug_path(path);
        let lines = self.debug.breakpoints.enabled_lines(&path);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let bp: Vec<Value> = lines
            .iter()
            .map(|line| json!({ "line": (*line as i64) + 1 }))
            .collect();
        let args = json!({
            "source": {
                "name": name,
                "path": path.to_string_lossy(),
            },
            "breakpoints": bp,
            "lines": lines.iter().map(|l| (*l as i64) + 1).collect::<Vec<_>>(),
            "sourceModified": false,
        });
        let seq = client.request("setBreakpoints", args);
        self.debug.pending.insert(seq, DapPending::Ignore);
        self.debug.pending_breakpoints.insert(seq, path);
    }

    fn debug_send_all_breakpoints(&mut self) {
        for path in self.debug.breakpoints.paths() {
            self.debug_send_breakpoints_for(&path);
        }
    }

    fn debug_apply_breakpoint_response(&mut self, path: &Path, body: &Value) {
        let enabled = self.debug.breakpoints.enabled_lines(path);
        let mut updates: Vec<(usize, bool)> = Vec::new();
        if let Some(items) = body.get("breakpoints").and_then(Value::as_array) {
            for (i, item) in items.iter().enumerate() {
                let line = item
                    .get("line")
                    .and_then(Value::as_u64)
                    .map(|line| line.saturating_sub(1) as usize)
                    .or_else(|| enabled.get(i).copied());
                if let Some(line) = line {
                    let verified = item
                        .get("verified")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    updates.push((line, verified));
                }
            }
        }
        self.debug.breakpoints.apply_verified(path, &updates);
    }

    fn debug_send_launch(&mut self, config: &LaunchConfig) {
        let Some(client) = self.debug.client.clone() else {
            return;
        };
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        let args = launch_arguments(
            config,
            self.workspace.root.as_deref(),
            active_file_deref(&active_file),
            self.debug.no_debug,
        );
        let command = if config.request == "attach" {
            "attach"
        } else {
            "launch"
        };
        let seq = client.request(command, args);
        self.debug.pending.insert(seq, DapPending::Launch);
        self.debug.launch_sent = true;
    }

    fn debug_configure_session(&mut self, config: &LaunchConfig) {
        if self.debug.config_done_sent {
            return;
        }
        self.debug.config_done_sent = true;
        if !self.debug.launch_sent {
            self.debug_send_launch(config);
        }
        let Some(client) = self.debug.client.clone() else {
            return;
        };
        if self.debug.supports_config_done {
            let seq = client.request("setExceptionBreakpoints", json!({ "filters": [] }));
            self.debug.pending.insert(seq, DapPending::Ignore);
        }
        self.debug_send_all_breakpoints();
        let seq = client.request("configurationDone", Value::Null);
        self.debug.pending.insert(seq, DapPending::ConfigurationDone);
        if self.debug.status == DebugStatus::Starting {
            self.debug.status = DebugStatus::Running;
        }
        self.debug_autosave();
    }

    fn debug_autosave(&mut self) {
        // Breakpoints are kept in-memory for the session; persist them in the
        // workspace session state when available.
        self.schedule_session_save();
    }

    pub(crate) fn debug_remove_breakpoint(
        &mut self,
        path: &Path,
        line: usize,
        cx: &mut Context<Self>,
    ) {
        let path = normalize_debug_path(path);
        if self.debug.breakpoints.remove(&path, line) {
            self.status_message = Some(format!("Breakpoint removed at line {}", line + 1));
            if self.debug.is_active() && self.debug.client.is_some() {
                self.debug_send_breakpoints_for(&path);
            }
        }
        cx.notify();
    }

    pub(crate) fn debug_remove_all_breakpoints(&mut self, _cx: &mut Context<Self>) {
        let paths = self.debug.breakpoints.paths();
        if paths.is_empty() {
            return;
        }
        self.debug.breakpoints.clear();
        if self.debug.is_active() && self.debug.client.is_some() {
            for path in paths {
                self.debug_send_breakpoints_for(&path);
            }
        }
        self.status_message = Some("Removed all breakpoints".into());
    }

    pub(crate) fn debug_open_config_palette(&mut self) {
        self.refresh_launch_configs();
        if let Some(error) = self.debug.config_error.clone() {
            self.status_message = Some(error);
            return;
        }
        if self.debug.configs.is_empty() {
            self.status_message =
                Some("No launch configurations. Create .vscode/launch.json first.".into());
            return;
        }
        self.sidebar = SidebarView::Run;
        self.sidebar_visible = true;
        self.open_palette(PaletteMode::DebugConfigs);
    }

    pub(crate) fn debug_prompt_add_watch(&mut self) {
        self.sidebar = SidebarView::Run;
        self.sidebar_visible = true;
        self.debug.show_watch = true;
        self.open_input(InputPurpose::DebugWatch, "Add Watch Expression", "");
    }

    pub(crate) fn debug_add_watch(&mut self, expression: &str, cx: &mut Context<Self>) {
        if self.debug.add_watch(expression) {
            self.status_message = Some(format!("Added watch: {}", expression.trim()));
            self.sidebar = SidebarView::Run;
            self.sidebar_visible = true;
            self.debug.show_watch = true;
            self.debug_evaluate_watches();
        }
        cx.notify();
    }

    pub(crate) fn debug_remove_watch(&mut self, index: usize, _cx: &mut Context<Self>) {
        if self.debug.remove_watch(index) {
            self.status_message = Some("Removed watch expression".into());
        }
    }

    pub(crate) fn debug_create_launch_json(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Open a folder first to create launch.json".into());
            cx.notify();
            return;
        };
        let path = root.join(".vscode").join("launch.json");
        if !path.exists() {
            let _ = std::fs::create_dir_all(root.join(".vscode"));
            let body = "{\n    // Use IntelliSense to learn about possible attributes.\n    \"version\": \"0.2.0\",\n    \"configurations\": [\n        {\n            \"name\": \"Run current file\",\n            \"type\": \"python\",\n            \"request\": \"launch\",\n            \"program\": \"${file}\",\n            \"stopOnEntry\": true\n        }\n    ]\n}\n";
            if let Err(e) = std::fs::write(&path, body) {
                self.status_message = Some(format!("Cannot create launch.json: {e}"));
                cx.notify();
                return;
            }
            self.workspace.reload();
        }
        self.load_file(&path);
        self.focus = FocusArea::Editor;
        self.refresh_launch_configs();
        cx.notify();
    }

    pub(crate) fn debug_open_launch_json(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.debug_create_launch_json(cx);
    }

    pub(crate) fn debug_run_start(&mut self, no_debug: bool, cx: &mut Context<Self>) {
        self.refresh_launch_configs();
        if !no_debug && self.debug.is_paused() {
            self.debug_continue(cx);
            return;
        }
        if self.debug.is_active() {
            self.status_message = Some("A debug session is already running".into());
            cx.notify();
            return;
        }
        self.start_debugging(no_debug, cx);
    }

    pub fn start_debugging(&mut self, no_debug: bool, cx: &mut Context<Self>) {
        self.refresh_launch_configs();
        self.start_debugging_selected(no_debug, cx);
    }

    /// Start the currently selected configuration without reloading
    /// `launch.json` (used for transient extension-supplied configurations).
    pub(crate) fn start_debugging_selected(
        &mut self,
        no_debug: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(config) = self.debug.config().cloned() else {
            self.sidebar = SidebarView::Run;
            self.sidebar_visible = true;
            self.focus = FocusArea::Explorer;
            let msg = match &self.debug.config_error {
                Some(err) => format!("Run and Debug: invalid launch.json ({err})"),
                None => "Run and Debug: no launch configuration. Add .vscode/launch.json."
                    .to_string(),
            };
            self.status_message = Some(msg);
            cx.notify();
            return;
        };
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        let root = self.workspace.root.clone();

        // Explicit adapter command, then configured adapters, then inference.
        let command = if !config.adapter_command.is_empty() {
            Ok(config.adapter_command.clone())
        } else if let Some(cmd) = self
            .settings
            .debug_adapters
            .get(&config.kind)
            .filter(|cmd| !cmd.is_empty())
        {
            Ok(cmd.clone())
        } else {
            infer_adapter_command(&config.kind)
        };
        let mut command = match command {
            Ok(cmd) => cmd,
            Err(_) => {
                let msg = format!(
                    "No debug adapter for type '{}'. Add \"debugAdapterCommand\" to the launch configuration or \"bucode.debugAdapters\" to settings.json.",
                    config.kind
                );
                self.debug.status = DebugStatus::Idle;
                self.debug.no_debug = no_debug;
                self.debug.session_name = None;
                self.debug.session_type = None;
                self.debug.clear_session();
                self.debug.push_output(&msg);
                self.status_message = Some(msg);
                self.sidebar = SidebarView::Run;
                self.sidebar_visible = true;
                cx.notify();
                return;
            }
        };
        command = command
            .into_iter()
            .map(|part| {
                substitute_launch_vars(&part, root.as_deref(), active_file.as_deref())
            })
            .collect();

        let cwd = config
            .cwd
            .as_ref()
            .map(|c| {
                let resolved = substitute_launch_vars(c, root.as_deref(), active_file.as_deref());
                let p = PathBuf::from(resolved);
                if p.is_absolute() {
                    p
                } else if let Some(root) = &root {
                    root.join(p)
                } else {
                    p
                }
            })
            .or_else(|| root.clone());
        let env = config
            .env
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    substitute_launch_vars(v, root.as_deref(), active_file.as_deref()),
                )
            })
            .collect();

        if let Some(old) = self.debug.client.take() {
            old.shutdown();
        }
        self.debug.generation += 1;
        let generation = self.debug.generation;
        self.debug.clear_session();
        self.debug.status = DebugStatus::Starting;
        self.debug.session_name = Some(config.name.clone());
        self.debug.session_type = Some(config.kind.clone());
        self.debug.no_debug = no_debug;
        self.debug.output.clear();
        self.sidebar = SidebarView::Run;
        self.sidebar_visible = true;
        self.focus = FocusArea::Explorer;
        self.panel_visible = true;
        self.panel_tab = PanelTab::DebugConsole;

        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let callback: DapCallback = Arc::new(move |event| {
            let sender = sender.clone();
            sender.send(move |app| {
                weak.update(app, |wb, cx| {
                    wb.on_dap_event(generation, event);
                    cx.notify();
                });
            });
        });
        let spec = DapSpec { command, cwd, env };
        match DapClient::start(&spec, callback) {
            Ok(client) => {
                self.debug.client = Some(client.clone());
                self.debug.push_output(&format!(
                    "Debug adapter '{}' started for {}",
                    config.kind, config.name
                ));
                let init_args = json!({
                    "clientID": "bucode",
                    "clientName": "bucode",
                    "adapterID": config.kind,
                    "locale": "en-US",
                    "linesStartAt1": true,
                    "columnsStartAt1": true,
                    "pathFormat": "path",
                    "supportsRunInTerminalRequest": false,
                    "supportsMemoryReferences": false,
                    "supportsVariableType": true,
                    "supportsProgressReporting": false,
                    "supportsInvalidatedEvent": false,
                });
                let seq = client.request("initialize", init_args);
                self.debug.pending.insert(seq, DapPending::Initialize);
                self.debug.initialized_sent = false;
                self.status_message = Some(format!("Launching {}", config.name));
            }
            Err(e) => {
                self.debug.status = DebugStatus::Idle;
                self.debug.session_name = None;
                self.debug.session_type = None;
                self.debug.clear_session();
                self.debug.push_output(&format!("Debug adapter error: {e}"));
                self.status_message = Some(format!("Debug adapter failed: {e}"));
            }
        }
        cx.notify();
    }

    fn debug_evaluate_watches(&mut self) {
        if !self.debug.is_paused() {
            return;
        }
        let Some(client) = self.debug.client.clone() else {
            return;
        };
        let frame_id = self.debug.selected_frame;
        let entries: Vec<(usize, String)> = self
            .debug
            .watch
            .iter()
            .enumerate()
            .map(|(i, entry)| (i, entry.expression.clone()))
            .collect();
        for (index, expression) in entries {
            let mut args = json!({
                "expression": expression,
                "context": "watch",
            });
            if let Some(frame_id) = frame_id {
                args["frameId"] = json!(frame_id);
            }
            let seq = client.request("evaluate", args);
            self.debug
                .pending
                .insert(seq, DapPending::EvaluateWatch(index));
        }
    }

    fn debug_reveal_frame(&mut self, frame: &DapStackFrame) {
        let Some(path) = frame.source.clone() else {
            return;
        };
        let target = normalize_debug_path(&path);
        let is_open = self.docs.iter().any(|open| {
            open.doc
                .path
                .as_deref()
                .is_some_and(|p| normalize_debug_path(p) == target)
        });
        if !is_open && path.is_file() {
            self.load_file(&path);
        }
        if let Some(idx) = self.docs.iter().position(|open| {
            open.doc
                .path
                .as_deref()
                .is_some_and(|p| normalize_debug_path(p) == target)
        }) {
            if self.active != Some(idx) {
                self.load_file(&path);
            }
            if let Some(idx) = self.active {
                if self.docs[idx]
                    .doc
                    .path
                    .as_deref()
                    .is_some_and(|p| normalize_debug_path(p) == target)
                {
                    let doc = &mut self.docs[idx].doc;
                    let line = frame.line.min(doc.line_count().saturating_sub(1));
                    let col = frame.column.min(doc.line_len(line));
                    doc.set_cursor(Position::new(line, col), false);
                    self.ensure_cursor_visible();
                }
            }
        }
    }

    fn debug_select_frame_state(&mut self, frame_id: i64) {
        let frame = self.debug.stack.iter().find(|f| f.id == frame_id).cloned();
        self.debug.scopes.clear();
        self.debug.variables.clear();
        self.debug.reset_watch_results();
        if let Some(frame) = frame {
            self.debug_reveal_frame(&frame);
        }
        if let Some(client) = self.debug.client.clone() {
            let seq = client.request("scopes", json!({ "frameId": frame_id }));
            self.debug.pending.insert(seq, DapPending::Scopes);
        }
        self.debug_evaluate_watches();
        self.debug_autosave();
    }

    pub(crate) fn on_dap_event(&mut self, generation: u64, event: DapEvent) {
        if generation != self.debug.generation {
            return;
        }
        match event {
            DapEvent::Log(line) => {
                if self.debug.is_active() {
                    self.debug.push_output(&line);
                }
            }
            DapEvent::Exited { code } => {
                if self.debug.is_active() {
                    if let Some(code) = code {
                        self.debug.push_output(&format!("[adapter exited with code {code}]"));
                    }
                    self.debug.status = DebugStatus::Terminated;
                    self.debug.clear_frames();
                    if let Some(client) = self.debug.client.take() {
                        client.shutdown();
                    }
                }
            }
            DapEvent::Response(resp) => {
                let pending_path = self.debug.pending_breakpoints.remove(&resp.request_seq);
                let pending = self
                    .debug
                    .pending
                    .remove(&resp.request_seq)
                    .unwrap_or(DapPending::Ignore);
                if !resp.success {
                    let msg = resp
                        .message
                        .clone()
                        .unwrap_or_else(|| "request failed".to_string());
                    self.debug
                        .push_output(&format!("[{}] error: {msg}", resp.command));
                    match pending {
                        DapPending::EvaluateWatch(index) => {
                            if let Some(entry) = self.debug.watch.get_mut(index) {
                                entry.value = Some(msg);
                                entry.error = true;
                            }
                        }
                        DapPending::EvaluateConsole => {
                            self.debug.push_output(&format!("< {msg}"));
                        }
                        DapPending::Initialize
                        | DapPending::Launch
                        | DapPending::ConfigurationDone => {
                            self.debug.status = DebugStatus::Terminated;
                            self.debug.clear_frames();
                            if let Some(client) = self.debug.client.take() {
                                client.shutdown();
                            }
                            self.status_message = Some(format!("Debug adapter error: {msg}"));
                        }
                        DapPending::Continue
                        | DapPending::Next
                        | DapPending::StepIn
                        | DapPending::StepOut
                        | DapPending::Pause => {
                            self.debug.push_output(&format!("< {msg}"));
                            self.status_message = Some(msg);
                        }
                        _ => {}
                    }
                    return;
                }
                if let Some(path) = pending_path.as_deref() {
                    self.debug_apply_breakpoint_response(path, &resp.body);
                }
                match pending {
                    DapPending::Initialize => {
                        if let Some(supported) = resp
                            .body
                            .get("supportsConfigurationDoneRequest")
                            .and_then(|v| v.as_bool())
                        {
                            self.debug.supports_config_done = supported;
                        } else {
                            // Most adapters implement configurationDone even
                            // if the capability is omitted.
                            self.debug.supports_config_done = true;
                        }
                        if let Some(config) = self.debug.configs.get(self.debug.selected).cloned()
                        {
                            if !self.debug.launch_sent {
                                self.debug_send_launch(&config);
                            }
                        }
                    }
                    DapPending::Launch => {
                        if self.debug.status == DebugStatus::Starting {
                            self.debug.status = DebugStatus::Running;
                            self.status_message = None;
                        }
                        if let Some(client) = self.debug.client.clone() {
                            let seq = client.request("threads", Value::Null);
                            self.debug.pending.insert(seq, DapPending::Threads);
                        }
                    }
                    DapPending::ConfigurationDone => {
                        if self.debug.status == DebugStatus::Starting {
                            self.debug.status = DebugStatus::Running;
                        }
                    }
                    DapPending::StackTrace => {
                        self.debug.stack.clear();
                        self.debug.selected_frame = None;
                        if let Some(frames) =
                            resp.body.get("stackFrames").and_then(|v| v.as_array())
                        {
                            for frame in frames {
                                let id = frame.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                                let name = frame
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("frame")
                                    .to_string();
                                let source_path = frame
                                    .get("source")
                                    .and_then(|s| s.get("path"))
                                    .and_then(|p| p.as_str())
                                    .filter(|p| !p.is_empty())
                                    .map(|p| PathBuf::from(p));
                                let line = frame
                                    .get("line")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(1)
                                    .max(1) as usize
                                    - 1;
                                let column = frame
                                    .get("column")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(1)
                                    .max(1) as usize
                                    - 1;
                                self.debug.stack.push(DapStackFrame {
                                    id,
                                    name,
                                    source: source_path,
                                    line,
                                    column,
                                });
                            }
                        }
                        if let Some(frame) = self.debug.stack.first().cloned() {
                            self.debug.selected_frame = Some(frame.id);
                            self.debug_select_frame_state(frame.id);
                        } else {
                            self.debug.scopes.clear();
                            self.debug.variables.clear();
                            self.debug.reset_watch_results();
                            self.debug_evaluate_watches();
                        }
                    }
                    DapPending::Scopes => {
                        self.debug.scopes.clear();
                        self.debug.variables.clear();
                        if let Some(scopes) =
                            resp.body.get("scopes").and_then(|v| v.as_array())
                        {
                            for scope in scopes {
                                let name = scope
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("Scope")
                                    .to_string();
                                let variables_reference = scope
                                    .get("variablesReference")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(0);
                                let expensive = scope
                                    .get("expensive")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                self.debug.scopes.push(DapScope {
                                    name,
                                    variables_reference,
                                    expensive,
                                });
                            }
                        }
                        let refs: Vec<i64> = self
                            .debug
                            .scopes
                            .iter()
                            .filter(|s| s.variables_reference > 0 && !s.expensive)
                            .map(|s| s.variables_reference)
                            .collect();
                        if let Some(client) = self.debug.client.clone() {
                            for var_ref in refs {
                                let seq = client.request(
                                    "variables",
                                    json!({ "variablesReference": var_ref }),
                                );
                                self.debug
                                    .pending
                                    .insert(seq, DapPending::Variables(var_ref));
                            }
                        }
                    }
                    DapPending::Variables(scope_ref) => {
                        let mut vars = Vec::new();
                        if let Some(items) =
                            resp.body.get("variables").and_then(|v| v.as_array())
                        {
                            for var in items {
                                let name = var
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let value = var
                                    .get("value")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let kind = var
                                    .get("type")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string);
                                let variables_reference = var
                                    .get("variablesReference")
                                    .and_then(|v| v.as_i64())
                                    .unwrap_or(0);
                                vars.push(DapVariable {
                                    name,
                                    value,
                                    kind,
                                    variables_reference,
                                });
                            }
                        }
                        self.debug.variables.insert(scope_ref, vars);
                    }
                    DapPending::Threads => {
                        self.debug.threads.clear();
                        if let Some(threads) =
                            resp.body.get("threads").and_then(|v| v.as_array())
                        {
                            for t in threads {
                                let id = t.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                                let name = t
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("thread")
                                    .to_string();
                                self.debug.threads.push(DapThread { id, name });
                            }
                        }
                        if self.debug.status == DebugStatus::Paused
                            && self.debug.stack.is_empty()
                        {
                            if let Some(thread) = self.debug.threads.first() {
                                let thread_id = thread.id;
                                self.debug.active_thread = Some(thread_id);
                                if let Some(client) = self.debug.client.clone() {
                                    let seq = client.request(
                                        "stackTrace",
                                        json!({
                                            "threadId": thread_id,
                                            "startFrame": 0,
                                            "levels": 20,
                                        }),
                                    );
                                    self.debug.pending.insert(seq, DapPending::StackTrace);
                                }
                            }
                        }
                    }
                    DapPending::Evaluate => {
                        let result = parse_evaluate_result(&resp.body);
                        self.debug.push_output(&format!("> {result}"));
                    }
                    DapPending::EvaluateConsole => {
                        let result = parse_evaluate_result(&resp.body);
                        self.debug.push_output(&result);
                    }
                    DapPending::EvaluateWatch(index) => {
                        let result = parse_evaluate_result(&resp.body);
                        if let Some(entry) = self.debug.watch.get_mut(index) {
                            entry.value = Some(result);
                            entry.error = false;
                        }
                    }
                    DapPending::Ignore
                    | DapPending::Continue
                    | DapPending::Next
                    | DapPending::StepIn
                    | DapPending::StepOut
                    | DapPending::Pause => {}
                }
            }
            DapEvent::Event { event, body } => match event.as_str() {
                "initialized" => {
                    self.debug.initialized_sent = true;
                    if let Some(config) =
                        self.debug.configs.get(self.debug.selected).cloned()
                    {
                        self.debug_configure_session(&config);
                    }
                }
                "stopped" => {
                    let reason = body
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("breakpoint")
                        .to_string();
                    self.debug.status = DebugStatus::Paused;
                    self.debug.stop_reason = Some(reason);
                    self.debug.clear_frames();
                    let thread_id = body
                        .get("threadId")
                        .and_then(|v| v.as_i64())
                        .or(self.debug.active_thread)
                        .or_else(|| self.debug.threads.first().map(|t| t.id));
                    self.debug.active_thread = thread_id;
                    let desc = body
                        .get("description")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Paused on breakpoint");
                    self.status_message = Some(desc.to_string());
                    if let Some(thread_id) = thread_id {
                        if let Some(client) = self.debug.client.clone() {
                            let seq = client.request(
                                "stackTrace",
                                json!({
                                    "threadId": thread_id,
                                    "startFrame": 0,
                                    "levels": 20,
                                }),
                            );
                            self.debug.pending.insert(seq, DapPending::StackTrace);
                        }
                    } else if let Some(client) = self.debug.client.clone() {
                        let seq = client.request("threads", Value::Null);
                        self.debug.pending.insert(seq, DapPending::Threads);
                    }
                }
                "continued" => {
                    self.debug.status = DebugStatus::Running;
                    self.debug.stop_reason = None;
                    self.debug.clear_frames();
                }
                "output" => {
                    if let Some(text) = body.get("output").and_then(|v| v.as_str()) {
                        let category = body
                            .get("category")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if category != "telemetry" {
                            self.debug.push_output(text);
                        }
                    }
                }
                "exited" => {
                    let code = body.get("exitCode").and_then(|v| v.as_i64());
                    if let Some(code) = code {
                        self.debug.push_output(&format!("[process exited with code {code}]"));
                    }
                    self.debug.status = DebugStatus::Terminated;
                    self.debug.clear_frames();
                    if let Some(client) = self.debug.client.take() {
                        client.shutdown();
                    }
                    self.status_message = Some("Debug session ended".into());
                }
                "terminated" => {
                    if self.debug.status != DebugStatus::Terminated {
                        self.debug.status = DebugStatus::Terminated;
                        self.debug.clear_frames();
                        if let Some(client) = self.debug.client.take() {
                            client.shutdown();
                        }
                        self.status_message = Some("Debug session ended".into());
                    }
                }
                "breakpoint" => {
                    if let Some(bp) = body.get("breakpoint") {
                        let verified = bp.get("verified").and_then(Value::as_bool).unwrap_or(false);
                        let source = bp
                            .get("source")
                            .and_then(|s| s.get("path"))
                            .and_then(Value::as_str);
                        let line = bp
                            .get("line")
                            .and_then(Value::as_u64)
                            .map(|line| line.saturating_sub(1) as usize);
                        if let (Some(path), Some(line)) = (source, line) {
                            self.debug
                                .breakpoints
                                .apply_verified(Path::new(path), &[(line, verified)]);
                        }
                    }
                }
                "module" | "loadedSource" | "thread" | "process"
                | "capabilities" | "memory" | "invalidated" => {}
                _ => {}
            },
        }
    }

    fn debug_thread_id(&self) -> Option<i64> {
        self.debug
            .active_thread
            .or(self.debug.current_frame().map(|f| f.id))
            .or_else(|| self.debug.threads.first().map(|t| t.id))
    }

    pub(crate) fn debug_continue(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.debug.client.clone() else {
            self.status_message = Some("No active debug session".into());
            cx.notify();
            return;
        };
        if !self.debug.is_paused() {
            return;
        }
        let Some(thread_id) = self.debug_thread_id() else {
            self.status_message = Some("No debug thread to continue".into());
            cx.notify();
            return;
        };
        let seq = client.request(
            "continue",
            json!({ "threadId": thread_id, "singleThread": false }),
        );
        self.debug.pending.insert(seq, DapPending::Continue);
        self.debug.status = DebugStatus::Running;
        self.debug.stop_reason = None;
        self.debug.clear_frames();
        self.status_message = None;
        cx.notify();
    }

    fn debug_step_command(&mut self, command: &str, pending: DapPending, cx: &mut Context<Self>) {
        let Some(client) = self.debug.client.clone() else {
            self.status_message = Some("No active debug session".into());
            cx.notify();
            return;
        };
        if !self.debug.is_active() {
            self.status_message = Some("Debug session is not paused".into());
            cx.notify();
            return;
        }
        if !self.debug.is_paused() {
            self.status_message = Some("Debug session is not paused".into());
            cx.notify();
            return;
        }
        let thread_id = self.debug_thread_id().unwrap_or(1);
        let seq = client.request(command, json!({ "threadId": thread_id }));
        self.debug.pending.insert(seq, pending);
        self.debug.status = DebugStatus::Running;
        self.debug.stop_reason = None;
        self.debug.clear_frames();
        self.status_message = None;
        cx.notify();
    }

    pub(crate) fn debug_step_over(&mut self, cx: &mut Context<Self>) {
        self.debug_step_command("next", DapPending::Next, cx);
    }

    pub(crate) fn debug_step_into(&mut self, cx: &mut Context<Self>) {
        self.debug_step_command("stepIn", DapPending::StepIn, cx);
    }

    pub(crate) fn debug_step_out(&mut self, cx: &mut Context<Self>) {
        self.debug_step_command("stepOut", DapPending::StepOut, cx);
    }

    pub(crate) fn debug_pause(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.debug.client.clone() else {
            self.status_message = Some("No active debug session".into());
            cx.notify();
            return;
        };
        if !self.debug.is_active() {
            return;
        }
        let thread_id = self.debug_thread_id().unwrap_or(1);
        let seq = client.request("pause", json!({ "threadId": thread_id }));
        self.debug.pending.insert(seq, DapPending::Pause);
        cx.notify();
    }

    /// Close an adapter off the UI thread after a short grace period so a
    /// preceding `disconnect` request is written and handled before SIGKILL.
    fn debug_dispose_client_later(client: DapClient, delay_ms: u64) {
        let _ = std::thread::Builder::new()
            .name("bucode-dap-reap".into())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                client.shutdown();
            });
    }

    pub(crate) fn debug_stop(&mut self, cx: &mut Context<Self>) {
        let had_session = self.debug.is_active() || self.debug.client.is_some();
        let was_active = self.debug.is_active();
        self.debug.generation = self.debug.generation.wrapping_add(1);
        if let Some(client) = self.debug.client.take() {
            if was_active {
                let _ = client.request(
                    "disconnect",
                    json!({ "restart": false, "terminateDebuggee": true }),
                );
            }
            Self::debug_dispose_client_later(client, 80);
        }
        self.debug.status = DebugStatus::Terminated;
        self.debug.clear_session();
        if had_session {
            self.status_message = Some("Debug session stopped".into());
        } else {
            self.status_message = Some("No active debug session".into());
        }
        cx.notify();
    }

    pub(crate) fn debug_restart(&mut self, cx: &mut Context<Self>) {
        if !self.debug.is_active() && self.debug.session_name.is_none() {
            self.status_message = Some("No debug session to restart".into());
            cx.notify();
            return;
        }
        let no_debug = self.debug.no_debug;
        let was_active = self.debug.is_active();
        self.debug.generation = self.debug.generation.wrapping_add(1);
        if let Some(client) = self.debug.client.take() {
            if was_active {
                let _ = client.request(
                    "disconnect",
                    json!({ "restart": true, "terminateDebuggee": true }),
                );
            }
            Self::debug_dispose_client_later(client, 80);
        }
        self.debug.status = DebugStatus::Idle;
        self.debug.clear_session();
        self.start_debugging(no_debug, cx);
    }

    pub(crate) fn debug_select_frame(&mut self, frame_id: i64, cx: &mut Context<Self>) {
        if !self.debug.stack.iter().any(|f| f.id == frame_id) {
            return;
        }
        self.debug.selected_frame = Some(frame_id);
        self.debug_select_frame_state(frame_id);
        cx.notify();
    }

    pub fn debug_evaluate(&mut self, expression: &str, cx: &mut Context<Self>) {
        let Some(client) = self.debug.client.clone() else {
            self.status_message = Some("No active debug session".into());
            cx.notify();
            return;
        };
        let expr = expression.trim();
        if expr.is_empty() {
            return;
        }
        let frame_id = if self.debug.is_paused() {
            self.debug.selected_frame
        } else {
            None
        };
        self.debug.push_output(&format!("> {expr}"));
        let mut args = json!({
            "expression": expr,
            "context": "repl",
        });
        if let Some(frame_id) = frame_id {
            args["frameId"] = json!(frame_id);
        }
        let seq = client.request("evaluate", args);
        self.debug.pending.insert(seq, DapPending::Evaluate);
        cx.notify();
    }

    pub(crate) fn debug_console_submit(&mut self) {
        let expression = self.debug.console_input.trim().to_string();
        if expression.is_empty() {
            return;
        }
        self.debug.console_input.clear();
        self.debug.push_output(&format!("> {expression}"));
        let Some(client) = self.debug.client.clone() else {
            self.debug
                .push_output("< debug session is not active >");
            return;
        };
        let frame_id = if self.debug.is_paused() {
            self.debug.selected_frame
        } else {
            None
        };
        let mut args = json!({
            "expression": expression,
            "context": "repl",
        });
        if let Some(frame_id) = frame_id {
            args["frameId"] = json!(frame_id);
        }
        let seq = client.request("evaluate", args);
        self.debug.pending.insert(seq, DapPending::EvaluateConsole);
    }

    pub(crate) fn debug_console_key(
        &mut self,
        e: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers;
        match key {
            "Escape" => {
                self.focus = FocusArea::Editor;
            }
            "Return" | "KP_Enter" => {
                self.debug_console_submit();
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    super::delete_word_backward(&mut self.debug.console_input);
                } else {
                    self.debug.console_input.pop();
                }
            }
            "Delete" if mods.control => {
                super::delete_word_forward(&mut self.debug.console_input);
            }
            "space" => {
                if !mods.control && !mods.alt {
                    self.debug.console_input.push(' ');
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            self.debug.console_input.push_str(ch);
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn debug_open_console(&mut self, cx: &mut Context<Self>) {
        self.panel_visible = true;
        self.panel_tab = PanelTab::DebugConsole;
        self.focus = FocusArea::DebugConsole;
        cx.notify();
    }
}

fn active_file_deref(file: &Option<PathBuf>) -> Option<&Path> {
    file.as_deref()
}
