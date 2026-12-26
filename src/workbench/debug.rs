//! Workbench side of the debugger: launch configuration selection, DAP
//! session lifecycle, breakpoints, call stack/variables, debug toolbar and
//! Debug Console output.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use blenderui::prelude::*;
use serde_json::{Value, json};

use crate::model::launch::{
    LaunchConfig, infer_adapter_command, launch_arguments, load_launch_configs,
    substitute_launch_vars,
};
use crate::services::dap::{DapCallback, DapClient, DapEvent, DapSpec};

use super::{FocusArea, PanelTab, SidebarView, Workbench};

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
    /// 0-based breakpoint lines keyed by canonical file path.
    pub breakpoints: BTreeMap<PathBuf, BTreeSet<usize>>,
    client: Option<DapClient>,
    generation: u64,
    pending: HashMap<i64, DapPending>,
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
            breakpoints: BTreeMap::new(),
            client: None,
            generation: 0,
            pending: HashMap::new(),
            initialized_sent: false,
            launch_sent: false,
            config_done_sent: false,
            supports_config_done: false,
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

    pub fn is_paused(&self) -> bool {
        self.status == DebugStatus::Paused
    }

    pub fn has_console(&self) -> bool {
        self.is_active() || self.session_name.is_some() || !self.output.is_empty()
    }

    pub fn config(&self) -> Option<&LaunchConfig> {
        self.configs.get(self.selected)
    }

    pub fn breakpoint_lines(&self, path: &Path) -> Option<&BTreeSet<usize>> {
        self.breakpoints.get(path)
    }

    pub fn has_breakpoint(&self, path: &Path, line: usize) -> bool {
        self.breakpoints
            .get(path)
            .is_some_and(|lines| lines.contains(&line))
    }

    pub fn breakpoint_count(&self) -> usize {
        self.breakpoints.values().map(|set| set.len()).sum()
    }

    pub fn current_frame(&self) -> Option<&DapStackFrame> {
        let id = self.selected_frame?;
        self.stack.iter().find(|f| f.id == id).or_else(|| self.stack.first())
    }

    pub fn execution_location(&self, path: &Path) -> Option<usize> {
        if self.status != DebugStatus::Paused {
            return None;
        }
        let frame = self.stack.first()?;
        let src = frame.source.as_ref()?;
        if src == path {
            Some(frame.line)
        } else {
            None
        }
    }

    fn push_output(&mut self, text: &str) {
        for line in text.replace('\r', "").split('\n') {
            if line.is_empty() && text.ends_with('\n') {
                continue;
            }
            self.output.push(line.to_string());
        }
        if self.output.len() > 2000 {
            let drop = self.output.len() - 2000;
            self.output.drain(..drop);
        }
    }

    fn clear_frames(&mut self) {
        self.stack.clear();
        self.selected_frame = None;
        self.scopes.clear();
        self.variables.clear();
    }

    fn clear_session(&mut self) {
        self.stack.clear();
        self.selected_frame = None;
        self.scopes.clear();
        self.variables.clear();
        self.threads.clear();
        self.pending.clear();
        self.active_thread = None;
        self.stop_reason = None;
        self.initialized_sent = false;
        self.launch_sent = false;
        self.config_done_sent = false;
        self.supports_config_done = false;
    }
}

impl Workbench {
    pub(crate) fn refresh_launch_configs(&mut self) {
        let Some(root) = self.workspace.root.clone() else {
            self.debug.configs.clear();
            self.debug.config_error = None;
            return;
        };
        let (configs, error) = load_launch_configs(&root);
        self.debug.configs = configs;
        self.debug.config_error = error;
        if self.debug.selected >= self.debug.configs.len() {
            self.debug.selected = self.debug.configs.len().saturating_sub(1);
        }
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
            self.status_message = Some("Save the file before adding a breakpoint".into());
            cx.notify();
            return;
        };
        let now_set = {
            let entry = self.debug.breakpoints.entry(path.clone()).or_default();
            if entry.contains(&line) {
                entry.remove(&line);
                false
            } else {
                entry.insert(line);
                true
            }
        };
        if self
            .debug
            .breakpoints
            .get(&path)
            .is_some_and(|lines| lines.is_empty())
        {
            self.debug.breakpoints.remove(&path);
        }
        self.status_message = Some(format!(
            "{} breakpoint at line {}",
            if now_set { "Added" } else { "Removed" },
            line + 1
        ));
        if self.debug.is_active() && self.debug.client.is_some() {
            self.debug_send_breakpoints_for(&path);
        }
        cx.notify();
    }

    fn debug_send_breakpoints_for(&mut self, path: &Path) {
        let Some(client) = self.debug.client.clone() else {
            return;
        };
        let lines: Vec<usize> = self
            .debug
            .breakpoints
            .get(path)
            .map(|set| set.iter().copied().collect())
            .unwrap_or_default();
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
    }

    fn debug_send_all_breakpoints(&mut self) {
        let paths: Vec<PathBuf> = self.debug.breakpoints.keys().cloned().collect();
        for path in paths {
            self.debug_send_breakpoints_for(&path);
        }
    }

    fn debug_send_launch(&mut self, config: &LaunchConfig) {
        let Some(client) = self.debug.client.clone() else {
            return;
        };
        let active_file = self
            .active_doc()
            .and_then(|o| o.doc.path.clone());
        let args = launch_arguments(
            config,
            self.workspace.root.as_deref(),
            active_file_deref(&active_file),
            self.debug.no_debug,
        );
        let seq = client.request("launch", args);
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
        if let Some(lines) = self.debug.breakpoints.get_mut(path) {
            lines.remove(&line);
            if lines.is_empty() {
                self.debug.breakpoints.remove(path);
            }
        }
        if self.debug.is_active() && self.debug.client.is_some() {
            self.debug_send_breakpoints_for(path);
        }
        cx.notify();
    }

    pub(crate) fn debug_open_launch_json(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
        let _ = window;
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

        // Explicit adapter command or infer from launch type.
        let mut command = if config.adapter_command.is_empty() {
            match infer_adapter_command(&config.kind) {
                Ok(cmd) => cmd,
                Err(e) => {
                    self.status_message = Some(e.clone());
                    self.debug.status = DebugStatus::Terminated;
                    self.debug.session_name = Some(config.name.clone());
                    self.debug.push_output(&format!("Debug adapter error: {e}"));
                    self.panel_visible = true;
                    self.panel_tab = PanelTab::DebugConsole;
                    cx.notify();
                    return;
                }
            }
        } else {
            config.adapter_command.clone()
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
                self.debug.status = DebugStatus::Terminated;
                self.debug.push_output(&format!("Debug adapter error: {e}"));
                self.status_message = Some(format!("Debug adapter failed: {e}"));
            }
        }
        cx.notify();
    }

    pub(crate) fn on_dap_event(&mut self, generation: u64, event: DapEvent) {
        if generation != self.debug.generation {
            return;
        }
        match event {
            DapEvent::Log(line) => {
                self.debug.push_output(&format!("[adapter] {line}"));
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
                    if matches!(
                        pending,
                        DapPending::Initialize | DapPending::Launch | DapPending::ConfigurationDone
                    ) {
                        self.debug.status = DebugStatus::Terminated;
                        self.debug.clear_frames();
                        if let Some(client) = self.debug.client.take() {
                            client.shutdown();
                        }
                        self.status_message = Some(format!("Debug adapter error: {msg}"));
                    }
                    return;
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
                        if let Some(frame) = self.debug.stack.first() {
                            self.debug.selected_frame = Some(frame.id);
                            let frame_id = frame.id;
                            if let Some(client) = self.debug.client.clone() {
                                let seq = client.request(
                                    "scopes",
                                    json!({ "frameId": frame_id }),
                                );
                                self.debug.pending.insert(seq, DapPending::Scopes);
                            }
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
                        if let Some(result) = resp.body.get("result").and_then(|v| v.as_str()) {
                            self.debug.push_output(&format!("> {result}"));
                        }
                    }
                    DapPending::Ignore
                    | DapPending::Launch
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
                    self.debug.stop_reason = Some(reason.clone());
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
                "breakpoint" | "module" | "loadedSource" | "thread" | "process"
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
        let thread_id = self.debug_thread_id().unwrap_or(1);
        let seq = client.request("continue", json!({ "threadId": thread_id }));
        self.debug.pending.insert(seq, DapPending::Continue);
        self.debug.status = DebugStatus::Running;
        self.debug.stop_reason = None;
        self.debug.clear_frames();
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
        let thread_id = self.debug_thread_id().unwrap_or(1);
        let seq = client.request(command, json!({ "threadId": thread_id }));
        self.debug.pending.insert(seq, pending);
        self.debug.status = DebugStatus::Running;
        self.debug.stop_reason = None;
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

    pub(crate) fn debug_stop(&mut self, cx: &mut Context<Self>) {
        let had_session = self.debug.is_active() || self.debug.client.is_some();
        if let Some(client) = self.debug.client.take() {
            let seq = client.request("disconnect", json!({ "restart": false }));
            let _ = seq;
            client.shutdown();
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
        self.debug_stop(cx);
        self.start_debugging(no_debug, cx);
    }

    pub(crate) fn debug_select_frame(&mut self, frame_id: i64, cx: &mut Context<Self>) {
        if !self.debug.stack.iter().any(|f| f.id == frame_id) {
            return;
        }
        self.debug.selected_frame = Some(frame_id);
        self.debug.scopes.clear();
        self.debug.variables.clear();
        if let Some(client) = self.debug.client.clone() {
            let seq = client.request("scopes", json!({ "frameId": frame_id }));
            self.debug.pending.insert(seq, DapPending::Scopes);
        }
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
        let frame_id = self.debug.selected_frame;
        self.debug.push_output(&format!("> {expr}"));
        let args = json!({
            "expression": expr,
            "frameId": frame_id,
            "context": "repl",
        });
        let seq = client.request("evaluate", args);
        self.debug.pending.insert(seq, DapPending::Evaluate);
        cx.notify();
    }

    pub(crate) fn debug_open_console(&mut self, cx: &mut Context<Self>) {
        self.panel_visible = true;
        self.panel_tab = PanelTab::DebugConsole;
        cx.notify();
    }
}

fn active_file_deref(file: &Option<PathBuf>) -> Option<&Path> {
    file.as_deref()
}
