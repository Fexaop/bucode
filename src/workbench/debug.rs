//! Run and Debug: launch configurations, Debug Adapter Protocol session state
//! machine, the Run and Debug side bar, the floating debug toolbar and the
//! Debug Console panel.

use std::path::Path;
use std::sync::Arc;

use blenderui::prelude::*;
use serde_json::{Value, json};

use crate::model::debug::{
    DebugPhase, DebugState, LaunchConfig, StackFrame, adapter_command_from_raw, adapter_env,
    config_cwd, launch_json_path, launch_request_arguments, load_launch_configs,
    normalize_debug_path, parse_evaluate_result, parse_scopes, parse_stack_frames, parse_threads,
    parse_variables, resolve_launch_config,
};
use crate::model::document::Position;
use crate::services::dap::{DapCallback, DapClient, DapEvent, DapRequestTag, DapSpec};
use crate::services::lsp::command_available;

use super::{FocusArea, InputPurpose, PaletteMode, SidebarView, Workbench};

const MAX_DEBUG_OUTPUT: usize = 2000;

fn toggle_breakpoints_section(debug: &mut DebugState) {
    debug.show_breakpoints = !debug.show_breakpoints;
}

fn toggle_call_stack_section(debug: &mut DebugState) {
    debug.show_call_stack = !debug.show_call_stack;
}

fn toggle_variables_section(debug: &mut DebugState) {
    debug.show_variables = !debug.show_variables;
}

fn toggle_watch_section(debug: &mut DebugState) {
    debug.show_watch = !debug.show_watch;
}

fn auto_debug_adapter(debug_type: &str) -> Option<Vec<String>> {
    let command: &[&str] = match debug_type {
        "lldb" | "cppdbg" | "gdb" => {
            if command_available("lldb-dap") {
                &["lldb-dap"]
            } else {
                return None;
            }
        }
        "go" | "delve" | "dlv" => {
            if command_available("dlv") {
                &["dlv", "dap"]
            } else {
                return None;
            }
        }
        "python" | "debugpy" => {
            if command_available("python3") {
                &["python3", "-m", "debugpy.adapter"]
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(command.iter().map(|s| s.to_string()).collect())
}

fn evaluate_arguments(expression: &str, frame_id: Option<i64>, context: &str) -> Value {
    let mut args = json!({
        "expression": expression,
        "context": context,
    });
    if let Some(frame_id) = frame_id {
        args["frameId"] = json!(frame_id);
    }
    args
}

impl Workbench {
    // ---- configuration loading ---------------------------------------------

    /// Reload `<workspace>/.vscode/launch.json`, preserving the selected
    /// configuration by name when possible.
    pub fn reload_debug_configs(&mut self) {
        let root = self.workspace.root.clone();
        self.debug_configs_root = root.clone();
        let Some(root) = root else {
            self.debug.configs.clear();
            self.debug.configs_error = None;
            self.debug.selected_config = 0;
            return;
        };
        let previous = self.debug.selected_config().map(|c| c.name.clone());
        match load_launch_configs(&root) {
            Ok(configs) => {
                self.debug.configs_error = None;
                let selected = previous
                    .and_then(|name| configs.iter().position(|c| c.name == name))
                    .unwrap_or_else(|| {
                        self.debug
                            .selected_config
                            .min(configs.len().saturating_sub(1))
                    });
                self.debug.configs = configs;
                self.debug.selected_config = selected;
            }
            Err(error) => {
                self.debug.configs.clear();
                self.debug.configs_error = Some(error);
                self.debug.selected_config = 0;
            }
        }
    }

    pub(crate) fn ensure_debug_configs(&mut self) {
        if self.debug_configs_root != self.workspace.root {
            self.reload_debug_configs();
        }
    }

    /// A folder change cancels the current session and loads the new folder's
    /// launch configurations. Breakpoints and watch expressions are kept, just
    /// like VS Code.
    pub(crate) fn debug_reset_workspace(&mut self, _cx: &mut Context<Self>) {
        self.debug_generation = self.debug_generation.wrapping_add(1);
        if let Some(client) = self.debug_client.take() {
            client.shutdown();
        }
        self.debug_launch_config = None;
        self.debug_pending_pause = false;
        self.debug_adapter_ready = false;
        self.debug.end_session(false, None);
        self.reload_debug_configs();
    }

    fn resolve_adapter_command(&self, config: &LaunchConfig) -> Result<Vec<String>, String> {
        if let Some(command) = adapter_command_from_raw(&config.raw) {
            return Ok(command);
        }
        if let Some(command) = self
            .settings
            .debug_adapters
            .get(&config.debug_type)
            .filter(|command| !command.is_empty())
        {
            return Ok(command.clone());
        }
        if let Some(command) = auto_debug_adapter(&config.debug_type) {
            return Ok(command);
        }
        Err(format!(
            "No debug adapter for type '{}'. Add \"debugAdapterCommand\" to the launch configuration or \"bucode.debugAdapters\" to settings.json.",
            config.debug_type
        ))
    }

    // ---- starting / stopping sessions --------------------------------------

    pub(crate) fn debug_start(&mut self, cx: &mut Context<Self>) {
        match self.debug.phase {
            DebugPhase::Stopped => self.debug_continue(cx),
            DebugPhase::Starting | DebugPhase::Running => {}
            DebugPhase::Idle | DebugPhase::Terminated => {
                self.ensure_debug_configs();
                if let Some(error) = self.debug.configs_error.clone() {
                    self.status_message = Some(error);
                    self.sidebar = SidebarView::Debug;
                    self.sidebar_visible = true;
                    return;
                }
                if self.debug.configs.is_empty() {
                    self.status_message = Some(
                        "No launch configurations. Create .vscode/launch.json to start debugging."
                            .into(),
                    );
                    self.sidebar = SidebarView::Debug;
                    self.sidebar_visible = true;
                    self.focus = FocusArea::Debug;
                    return;
                }
                let idx = self
                    .debug
                    .selected_config
                    .min(self.debug.configs.len().saturating_sub(1));
                self.debug_launch_idx(idx, cx);
            }
        }
    }

    fn debug_launch_idx(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(raw_config) = self.debug.configs.get(idx).cloned() else {
            self.status_message = Some("Debug configuration no longer exists".into());
            return;
        };
        let workspace = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|open| open.doc.path.clone());
        let resolved =
            resolve_launch_config(&raw_config, workspace.as_deref(), active_file.as_deref());
        let adapter_command = match self.resolve_adapter_command(&resolved) {
            Ok(command) => command,
            Err(error) => {
                self.status_message = Some(error.clone());
                self.debug_console_line(error);
                return;
            }
        };
        let cwd = config_cwd(&resolved.raw)
            .or_else(|| workspace.clone())
            .filter(|dir| dir.is_dir());
        let env = adapter_env(&resolved.raw);

        // Fill in cwd for adapters that spawn the debuggee themselves.
        let mut launch_config = resolved;
        if let Some(obj) = launch_config.raw.as_object_mut() {
            if !obj.contains_key("cwd") {
                if let Some(cwd) = &cwd {
                    obj.insert(
                        "cwd".to_string(),
                        Value::String(cwd.to_string_lossy().into_owned()),
                    );
                }
            }
        }

        self.debug_generation = self.debug_generation.wrapping_add(1);
        let generation = self.debug_generation;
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
        let spec = DapSpec {
            command: adapter_command.clone(),
            cwd: cwd.clone(),
            env,
        };
        let client = match DapClient::start(&spec, callback) {
            Ok(client) => client,
            Err(error) => {
                self.status_message = Some(error.clone());
                self.debug_console_line(error);
                return;
            }
        };
        self.debug_client = Some(client.clone());
        self.debug_launch_config = Some(launch_config);
        self.debug.begin_session(idx);
        self.debug_pending_pause = false;
        self.debug_adapter_ready = false;
        self.debug_console_line(format!("Debug adapter: {}", adapter_command.join(" ")));
        self.status_message = Some(format!("Starting debug session: {}", raw_config.name));

        let init_args = json!({
            "clientID": "bucode",
            "clientName": "bucode",
            "adapterID": raw_config.debug_type,
            "locale": "en-US",
            "linesStartAt1": true,
            "columnsStartAt1": true,
            "pathFormat": "path",
            "supportsVariableType": true,
            "supportsVariablePaging": false,
            "supportsRunInTerminalRequest": false,
            "supportsStartDebuggingRequest": false,
        });
        if client
            .request("initialize", Some(init_args), DapRequestTag::Initialize)
            .is_none()
        {
            self.debug_fail("Debug adapter closed before initialize".into());
        }
    }

    fn debug_send_launch(&mut self) {
        let Some(client) = self.debug_client.clone() else {
            return;
        };
        let Some(config) = self.debug_launch_config.clone() else {
            self.debug_fail("Debug launch configuration is missing".into());
            return;
        };
        let arguments = launch_request_arguments(&config.raw);
        let (command, tag) = if config.request == "attach" {
            ("attach", DapRequestTag::Attach)
        } else {
            ("launch", DapRequestTag::Launch)
        };
        if client.request(command, Some(arguments), tag).is_none() {
            self.debug_fail("Debug adapter closed before launch".into());
        }
    }

    fn debug_send_breakpoints_for_path(&self, path: &Path) {
        let Some(client) = &self.debug_client else {
            return;
        };
        if !self.debug_adapter_ready {
            return;
        }
        let lines = self.debug.breakpoints.enabled_lines(path);
        let breakpoints: Vec<Value> = lines
            .iter()
            .map(|line| json!({ "line": line + 1 }))
            .collect();
        let dap_lines: Vec<Value> = lines.iter().map(|line| json!(line + 1)).collect();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let args = json!({
            "source": {
                "name": name,
                "path": path.to_string_lossy(),
            },
            "breakpoints": breakpoints,
            "lines": dap_lines,
            "sourceModified": false,
        });
        let _ = client.request(
            "setBreakpoints",
            Some(args),
            DapRequestTag::SetBreakpoints {
                path: normalize_debug_path(path),
            },
        );
    }

    fn debug_configure_adapter(&mut self) {
        let Some(client) = self.debug_client.clone() else {
            return;
        };
        self.debug_adapter_ready = true;
        for path in self.debug.breakpoints.paths() {
            self.debug_send_breakpoints_for_path(&path);
        }
        let _ = client.request(
            "setExceptionBreakpoints",
            Some(json!({ "filters": [] })),
            DapRequestTag::SetExceptionBreakpoints,
        );
        let _ = client.request(
            "configurationDone",
            Some(json!({})),
            DapRequestTag::ConfigurationDone,
        );
    }

    fn debug_request_threads(&self) {
        if let Some(client) = &self.debug_client {
            let _ = client.request("threads", None, DapRequestTag::Threads);
        }
    }

    fn debug_request_stack(&self, thread_id: i64) {
        if let Some(client) = &self.debug_client {
            let _ = client.request(
                "stackTrace",
                Some(json!({
                    "threadId": thread_id,
                    "startFrame": 0,
                    "levels": 50,
                })),
                DapRequestTag::StackTrace { thread_id },
            );
        }
    }

    fn debug_request_scopes(&self, frame_id: i64) {
        if let Some(client) = &self.debug_client {
            let _ = client.request(
                "scopes",
                Some(json!({ "frameId": frame_id })),
                DapRequestTag::Scopes { frame_id },
            );
        }
    }

    fn debug_request_variables(&self, variables_reference: i64) {
        if let Some(client) = &self.debug_client {
            let _ = client.request(
                "variables",
                Some(json!({ "variablesReference": variables_reference })),
                DapRequestTag::Variables {
                    variables_reference,
                },
            );
        }
    }

    fn debug_evaluate_watches(&self) {
        let Some(client) = &self.debug_client else {
            return;
        };
        if !self.debug.is_stopped() {
            return;
        }
        let frame_id = self.debug.selected_frame().map(|frame| frame.id);
        for entry in &self.debug.watch {
            let _ = client.request(
                "evaluate",
                Some(evaluate_arguments(&entry.expression, frame_id, "watch")),
                DapRequestTag::Evaluate {
                    expression: entry.expression.clone(),
                    frame_id,
                    context: "watch".to_string(),
                },
            );
        }
    }

    fn debug_thread_id(&self) -> Option<i64> {
        self.debug
            .thread_id
            .or_else(|| self.debug.threads.first().map(|thread| thread.id))
    }

    /// After paused frames arrive (or the user picks another frame), load the
    /// source, select the frame, ask for its scopes and evaluate watches.
    fn debug_frame_selected(&mut self) {
        self.debug.scopes.clear();
        self.debug.reset_watch_results();
        if let Some(frame) = self.debug.selected_frame().cloned() {
            self.debug_reveal_frame(&frame);
            self.debug_request_scopes(frame.id);
        }
        self.debug_evaluate_watches();
    }

    fn debug_reveal_frame(&mut self, frame: &StackFrame) {
        let Some(path) = frame.source.clone() else {
            return;
        };
        let is_open = self
            .docs
            .iter()
            .any(|open| open.doc.path.as_deref() == Some(path.as_path()));
        if !is_open && path.is_file() {
            self.load_file(&path);
        }
        if let Some(idx) = self.active {
            if self.docs[idx].doc.path.as_deref() == Some(path.as_path()) {
                let doc = &mut self.docs[idx].doc;
                let line = frame.line.min(doc.line_count().saturating_sub(1));
                let col = frame.column.min(doc.line_len(line));
                doc.set_cursor(Position::new(line, col), false);
                self.ensure_cursor_visible();
            }
        }
    }

    pub(crate) fn debug_select_frame(&mut self, idx: usize, _cx: &mut Context<Self>) {
        if idx >= self.debug.frames.len() {
            return;
        }
        self.debug.selected_frame = idx;
        self.debug_frame_selected();
    }

    pub(crate) fn debug_continue(&mut self, cx: &mut Context<Self>) {
        let _ = cx;
        if !self.debug.is_stopped() {
            return;
        }
        let Some(thread_id) = self.debug_thread_id() else {
            self.status_message = Some("No debug thread to continue".into());
            return;
        };
        let Some(client) = self.debug_client.clone() else {
            return;
        };
        let sent = client.request(
            "continue",
            Some(json!({ "threadId": thread_id, "singleThread": false })),
            DapRequestTag::Continue { thread_id },
        );
        if sent.is_some() {
            self.debug.phase = DebugPhase::Running;
            self.debug.clear_paused();
            self.debug.reset_watch_results();
            self.status_message = None;
        }
    }

    pub(crate) fn debug_pause(&mut self, _cx: &mut Context<Self>) {
        if !self.debug.is_running() {
            return;
        }
        let Some(client) = self.debug_client.clone() else {
            return;
        };
        if let Some(thread_id) = self.debug_thread_id() {
            let _ = client.request(
                "pause",
                Some(json!({ "threadId": thread_id })),
                DapRequestTag::Pause { thread_id },
            );
        } else {
            self.debug_pending_pause = true;
            let _ = client.request("threads", None, DapRequestTag::Threads);
        }
    }

    fn debug_step(&mut self, command: &str, tag_for: fn(i64) -> DapRequestTag) {
        if !self.debug.is_stopped() {
            return;
        }
        let Some(thread_id) = self.debug_thread_id() else {
            return;
        };
        let Some(client) = self.debug_client.clone() else {
            return;
        };
        let sent = client.request(
            command,
            Some(json!({ "threadId": thread_id })),
            tag_for(thread_id),
        );
        if sent.is_some() {
            self.debug.phase = DebugPhase::Running;
            self.debug.clear_paused();
            self.debug.reset_watch_results();
            self.status_message = None;
        }
    }

    pub(crate) fn debug_step_over(&mut self, _cx: &mut Context<Self>) {
        self.debug_step("next", |thread_id| DapRequestTag::Next { thread_id });
    }

    pub(crate) fn debug_step_into(&mut self, _cx: &mut Context<Self>) {
        self.debug_step("stepIn", |thread_id| DapRequestTag::StepIn { thread_id });
    }

    pub(crate) fn debug_step_out(&mut self, _cx: &mut Context<Self>) {
        self.debug_step("stepOut", |thread_id| DapRequestTag::StepOut { thread_id });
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

    pub(crate) fn debug_stop(&mut self, _cx: &mut Context<Self>) {
        if self.debug_client.is_none() && !self.debug.is_active() {
            return;
        }
        self.debug_generation = self.debug_generation.wrapping_add(1);
        let was_active = self.debug.is_active();
        if let Some(client) = self.debug_client.take() {
            if was_active {
                let _ = client.request(
                    "disconnect",
                    Some(json!({ "restart": false, "terminateDebuggee": true })),
                    DapRequestTag::Disconnect,
                );
            }
            Self::debug_dispose_client_later(client, 80);
        }
        self.debug_launch_config = None;
        self.debug_pending_pause = false;
        self.debug_adapter_ready = false;
        self.debug
            .end_session(false, Some("Debug session stopped".into()));
        self.status_message = Some("Debug session stopped".into());
    }

    pub(crate) fn debug_restart(&mut self, cx: &mut Context<Self>) {
        let Some(active_idx) = self.debug.active_config else {
            self.debug_start(cx);
            return;
        };
        let idx = active_idx.min(self.debug.configs.len().saturating_sub(1));
        self.debug_generation = self.debug_generation.wrapping_add(1);
        if let Some(client) = self.debug_client.take() {
            let _ = client.request(
                "disconnect",
                Some(json!({ "restart": true, "terminateDebuggee": true })),
                DapRequestTag::Disconnect,
            );
            Self::debug_dispose_client_later(client, 80);
        }
        self.debug_launch_config = None;
        self.debug_pending_pause = false;
        self.debug_adapter_ready = false;
        self.debug.end_session(false, None);
        if self.debug.configs.is_empty() {
            self.status_message = Some("No launch configuration to restart".into());
            return;
        }
        self.debug_launch_idx(idx, cx);
    }

    fn debug_finish(&mut self, natural: bool, message: Option<String>) {
        self.debug_generation = self.debug_generation.wrapping_add(1);
        if let Some(client) = self.debug_client.take() {
            client.shutdown();
        }
        self.debug_launch_config = None;
        self.debug_pending_pause = false;
        self.debug_adapter_ready = false;
        self.debug.end_session(natural, message.clone());
        if let Some(message) = message {
            self.status_message = Some(message);
        }
    }

    pub(crate) fn debug_fail(&mut self, message: String) {
        self.debug_finish(false, None);
        self.debug_console_line(message.clone());
        self.status_message = Some(message);
    }

    // ---- protocol events ----------------------------------------------------

    fn on_dap_event(&mut self, generation: u64, event: DapEvent) {
        if generation != self.debug_generation {
            return;
        }
        match event {
            DapEvent::Response { tag, result } => self.on_dap_response(tag, result),
            DapEvent::Event { name, body } => self.on_dap_notification(&name, &body),
            DapEvent::Exited { code } => {
                if self.debug_client.is_none() {
                    return;
                }
                let message = match code {
                    Some(code) => format!("Debug adapter exited with code {code}"),
                    None => "Debug adapter exited".to_string(),
                };
                if self.debug.is_active() {
                    self.debug_console_line(message.clone());
                    self.debug_finish(true, Some(message));
                }
            }
            DapEvent::Log(line) => {
                if self.debug.is_active() {
                    self.debug_console_line(line);
                }
            }
        }
    }

    fn on_dap_response(&mut self, tag: DapRequestTag, result: Result<Value, String>) {
        match tag {
            DapRequestTag::Initialize => match result {
                Ok(_) => self.debug_send_launch(),
                Err(error) => self.debug_fail(format!("Debug adapter initialize failed: {error}")),
            },
            DapRequestTag::Launch | DapRequestTag::Attach => match result {
                Ok(_) => {
                    if self.debug.phase == DebugPhase::Starting {
                        self.debug.phase = DebugPhase::Running;
                        self.status_message = None;
                        self.debug_request_threads();
                    }
                }
                Err(error) => self.debug_fail(format!("Debug launch failed: {error}")),
            },
            DapRequestTag::SetBreakpoints { path } => {
                if let Ok(body) = result {
                    let enabled = self.debug.breakpoints.enabled_lines(&path);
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
                    self.debug.breakpoints.apply_verified(&path, &updates);
                }
            }
            DapRequestTag::SetExceptionBreakpoints | DapRequestTag::ConfigurationDone => {
                if let Err(error) = result {
                    self.debug_console_line(format!("< {error}"));
                }
            }
            DapRequestTag::Threads => {
                if let Ok(body) = result {
                    let threads = parse_threads(&body);
                    let had_thread = self.debug.thread_id;
                    self.debug.threads = threads;
                    let known = self
                        .debug
                        .thread_id
                        .is_some_and(|id| self.debug.threads.iter().any(|t| t.id == id));
                    if !known {
                        self.debug.thread_id = self.debug.threads.first().map(|t| t.id);
                    }
                    if self.debug_pending_pause && self.debug.is_running() {
                        self.debug_pending_pause = false;
                        if let (Some(client), Some(thread_id)) =
                            (self.debug_client.clone(), self.debug.thread_id)
                        {
                            let _ = client.request(
                                "pause",
                                Some(json!({ "threadId": thread_id })),
                                DapRequestTag::Pause { thread_id },
                            );
                        }
                    }
                    if self.debug.is_stopped() && had_thread.is_none() {
                        if let Some(thread_id) = self.debug.thread_id {
                            self.debug_request_stack(thread_id);
                        }
                    }
                }
            }
            DapRequestTag::StackTrace { thread_id } => {
                if !self.debug.is_stopped() {
                    return;
                }
                if let Some(current) = self.debug.thread_id {
                    if current != thread_id {
                        return;
                    }
                }
                match result {
                    Ok(body) => {
                        self.debug.frames = parse_stack_frames(&body);
                        self.debug.selected_frame = 0;
                        if self.debug.frames.is_empty() {
                            self.debug.scopes.clear();
                            self.debug_evaluate_watches();
                        } else {
                            self.debug_frame_selected();
                        }
                    }
                    Err(error) => {
                        self.debug_console_line(format!("< stackTrace: {error}"));
                    }
                }
            }
            DapRequestTag::Scopes { frame_id } => {
                if !self.debug.is_stopped() {
                    return;
                }
                if self.debug.selected_frame().map(|f| f.id) != Some(frame_id) {
                    return;
                }
                if let Ok(body) = result {
                    self.debug.scopes = parse_scopes(&body);
                    let refs: Vec<i64> = self
                        .debug
                        .scopes
                        .iter()
                        .filter(|scope| !scope.expensive && scope.variables_reference > 0)
                        .map(|scope| scope.variables_reference)
                        .collect();
                    for reference in refs {
                        self.debug_request_variables(reference);
                    }
                }
            }
            DapRequestTag::Variables {
                variables_reference,
            } => {
                if let Ok(body) = result {
                    let variables = parse_variables(&body);
                    if let Some(scope) = self
                        .debug
                        .scopes
                        .iter_mut()
                        .find(|scope| scope.variables_reference == variables_reference)
                    {
                        scope.variables = variables;
                    }
                }
            }
            DapRequestTag::Evaluate {
                expression,
                frame_id,
                context,
            } => match result {
                Ok(body) => {
                    let value = parse_evaluate_result(&body);
                    if context == "watch" {
                        let current_frame = self.debug.selected_frame().map(|f| f.id);
                        if frame_id == current_frame {
                            for entry in &mut self.debug.watch {
                                if entry.expression == expression {
                                    entry.value = Some(value.clone());
                                    entry.error = false;
                                }
                            }
                        }
                    } else {
                        if value.is_empty() {
                            self.debug_console_line(String::new());
                        } else {
                            self.debug_console_line(value);
                        }
                    }
                }
                Err(error) => {
                    if context == "watch" {
                        let current_frame = self.debug.selected_frame().map(|f| f.id);
                        if frame_id == current_frame {
                            for entry in &mut self.debug.watch {
                                if entry.expression == expression {
                                    entry.value = Some(error.clone());
                                    entry.error = true;
                                }
                            }
                        }
                    } else {
                        self.debug_console_line(format!("< {error}"));
                    }
                }
            },
            DapRequestTag::Continue { .. }
            | DapRequestTag::Next { .. }
            | DapRequestTag::StepIn { .. }
            | DapRequestTag::StepOut { .. }
            | DapRequestTag::Pause { .. } => {
                if let Err(error) = result {
                    self.debug_console_line(format!("< {error}"));
                    self.status_message = Some(error);
                }
            }
            DapRequestTag::Disconnect | DapRequestTag::Terminate => {}
        }
    }

    fn on_dap_notification(&mut self, name: &str, body: &Value) {
        match name {
            "initialized" => self.debug_configure_adapter(),
            "stopped" => {
                if !self.debug.is_active() {
                    return;
                }
                let reason = body
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("pause")
                    .to_string();
                self.debug.phase = DebugPhase::Stopped;
                self.debug.clear_paused();
                self.debug.stop_reason = Some(reason);
                self.debug_pending_pause = false;
                self.debug.reset_watch_results();
                if let Some(thread_id) = body.get("threadId").and_then(Value::as_i64) {
                    self.debug.thread_id = Some(thread_id);
                }
                if let Some(thread_id) = self.debug.thread_id {
                    self.debug_request_stack(thread_id);
                } else {
                    self.debug_request_threads();
                }
                self.status_message = None;
            }
            "continued" => {
                if self.debug.phase == DebugPhase::Stopped {
                    self.debug.phase = DebugPhase::Running;
                    self.debug.clear_paused();
                    self.debug.reset_watch_results();
                    self.debug_pending_pause = false;
                    self.status_message = None;
                }
            }
            "output" => {
                if let Some(output) = body.get("output").and_then(Value::as_str) {
                    if !output.is_empty() {
                        self.debug.push_output(output);
                    }
                }
            }
            "exited" => {
                let code = body.get("exitCode").and_then(Value::as_i64);
                if let Some(code) = code {
                    self.debug_console_line(format!("Process exited with code {code}"));
                } else {
                    self.debug_console_line("Process exited".into());
                }
            }
            "terminated" => {
                if self.debug.is_active() {
                    self.debug_console_line("Debug session ended".into());
                    self.debug_finish(true, Some("Debug session ended".into()));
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
            _ => {}
        }
    }

    // ---- breakpoints / watches / launch.json --------------------------------

    pub(crate) fn debug_toggle_breakpoint(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.active_doc() else {
            return;
        };
        let Some(path) = open.doc.path.clone() else {
            self.status_message = Some("Cannot set a breakpoint in an untitled buffer".into());
            return;
        };
        let line = open.doc.cursor().line;
        self.debug_toggle_breakpoint_at(&path, line, cx);
    }

    pub(crate) fn debug_toggle_breakpoint_on_line(&mut self, line: usize, cx: &mut Context<Self>) {
        let Some(path) = self.active_doc().and_then(|open| open.doc.path.clone()) else {
            self.status_message = Some("Cannot set a breakpoint in an untitled buffer".into());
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
        let added = self.debug.breakpoints.toggle(path, line);
        self.status_message = Some(if added {
            format!("Breakpoint added at line {}", line + 1)
        } else {
            format!("Breakpoint removed at line {}", line + 1)
        });
        if self.debug.is_active() {
            self.debug_send_breakpoints_for_path(path);
        }
    }

    pub(crate) fn debug_toggle_breakpoint_enabled(
        &mut self,
        path: &Path,
        line: usize,
        _cx: &mut Context<Self>,
    ) {
        let path = normalize_debug_path(path);
        let current = self.debug.breakpoints.state_for(&path, line);
        let Some(current) = current else {
            return;
        };
        if self.debug.breakpoints.set_enabled(&path, line, !current) {
            self.status_message = Some(if current {
                format!("Breakpoint disabled at line {}", line + 1)
            } else {
                format!("Breakpoint enabled at line {}", line + 1)
            });
            if self.debug.is_active() {
                self.debug_send_breakpoints_for_path(&path);
            }
        }
    }

    pub(crate) fn debug_remove_breakpoint(
        &mut self,
        path: &Path,
        line: usize,
        _cx: &mut Context<Self>,
    ) {
        let path = normalize_debug_path(path);
        if self.debug.breakpoints.remove(&path, line) {
            self.status_message = Some(format!("Breakpoint removed at line {}", line + 1));
            if self.debug.is_active() {
                self.debug_send_breakpoints_for_path(&path);
            }
        }
    }

    pub(crate) fn debug_remove_all_breakpoints(&mut self, _cx: &mut Context<Self>) {
        let paths = self.debug.breakpoints.paths();
        if paths.is_empty() {
            return;
        }
        self.debug.breakpoints.clear();
        if self.debug.is_active() {
            for path in paths {
                self.debug_send_breakpoints_for_path(&path);
            }
        }
        self.status_message = Some("Removed all breakpoints".into());
    }

    pub(crate) fn debug_open_config_palette(&mut self) {
        self.ensure_debug_configs();
        if let Some(error) = self.debug.configs_error.clone() {
            self.status_message = Some(error);
            return;
        }
        if self.debug.configs.is_empty() {
            self.status_message =
                Some("No launch configurations. Create .vscode/launch.json first.".into());
            return;
        }
        self.sidebar = SidebarView::Debug;
        self.sidebar_visible = true;
        self.open_palette(PaletteMode::DebugConfigs);
    }

    pub(crate) fn debug_prompt_add_watch(&mut self) {
        self.sidebar = SidebarView::Debug;
        self.sidebar_visible = true;
        self.debug.show_watch = true;
        self.open_input(InputPurpose::DebugWatch, "Add Watch Expression", "");
    }

    pub(crate) fn debug_add_watch(&mut self, expression: &str, _cx: &mut Context<Self>) {
        if self.debug.add_watch(expression) {
            self.status_message = Some(format!("Added watch: {}", expression.trim()));
            self.sidebar = SidebarView::Debug;
            self.sidebar_visible = true;
            self.debug_evaluate_watches();
        }
    }

    pub(crate) fn debug_remove_watch(&mut self, index: usize, _cx: &mut Context<Self>) {
        if self.debug.remove_watch(index) {
            self.status_message = Some("Removed watch expression".into());
        }
    }

    pub(crate) fn debug_open_launch_json(&mut self, cx: &mut Context<Self>) {
        self.debug_create_launch_json(cx);
    }

    /// Create `.vscode/launch.json` with a starter configuration when it does
    /// not exist, then open it in the editor and reload configurations.
    pub(crate) fn debug_create_launch_json(&mut self, _cx: &mut Context<Self>) {
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Open a folder to configure debugging".into());
            return;
        };
        let path = launch_json_path(&root);
        if !path.exists() {
            let debug_type = match self.active_doc().map(|open| open.doc.language) {
                Some(crate::model::syntax::Language::Go) => "go",
                Some(crate::model::syntax::Language::Python) => "python",
                _ => "lldb",
            };
            let template = format!(
                r#"{{
    // Use IntelliSense to learn about possible attributes.
    // Set "debugAdapterCommand" or bucode.debugAdapters if your adapter is not on PATH.
    "version": "0.2.0",
    "configurations": [
        {{
            "name": "Debug Current File",
            "type": "{debug_type}",
            "request": "launch",
            "program": "${{file}}",
            "args": [],
            "cwd": "${{workspaceFolder}}",
            "stopOnEntry": false
        }}
    ]
}}
"#
            );
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(error) = std::fs::write(&path, template) {
                self.status_message = Some(format!("Cannot create launch.json: {error}"));
                return;
            }
            self.status_message = Some("Created .vscode/launch.json".into());
        }
        self.reload_debug_configs();
        self.load_file(&path);
        self.focus = FocusArea::Editor;
    }

    // ---- Debug Console ------------------------------------------------------

    pub(crate) fn debug_console_line(&mut self, line: String) {
        self.debug.output.push(line);
        if self.debug.output.len() > MAX_DEBUG_OUTPUT {
            let excess = self.debug.output.len() - MAX_DEBUG_OUTPUT;
            self.debug.output.drain(..excess);
        }
    }

    pub(crate) fn debug_console_submit(&mut self) {
        let expression = self.debug.console_input.trim().to_string();
        if expression.is_empty() {
            return;
        }
        self.debug.console_input.clear();
        self.debug_console_line(format!("> {expression}"));
        let Some(client) = self.debug_client.clone() else {
            self.debug_console_line("< debug session is not active >".into());
            return;
        };
        let frame_id = if self.debug.is_stopped() {
            self.debug.selected_frame().map(|frame| frame.id)
        } else {
            None
        };
        let args = evaluate_arguments(&expression, frame_id, "repl");
        if client
            .request(
                "evaluate",
                Some(args),
                DapRequestTag::Evaluate {
                    expression,
                    frame_id,
                    context: "repl".to_string(),
                },
            )
            .is_none()
        {
            self.debug_console_line("< debug adapter is closed >".into());
        }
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

    pub(crate) fn render_debug_console_body(&mut self, cx: &mut Context<Self>) -> Div {
        let mut lines = div().id("debug-console-lines").class("debug-console-lines");
        if self.debug.output.is_empty() {
            lines = lines.child(
                div()
                    .class("panel-empty")
                    .child("Debug Console output will appear here."),
            );
        } else {
            let skip = self.debug.output.len().saturating_sub(500);
            for (offset, line) in self.debug.output[skip..].iter().enumerate() {
                lines = lines.child(
                    div()
                        .id(format!("debug-output-{}", skip + offset))
                        .class("debug-console-line")
                        .child(line.clone()),
                );
            }
        }
        let focused = self.focus == FocusArea::DebugConsole;
        let mut input = span().class("debug-console-input");
        if self.debug.console_input.is_empty() {
            input = input.child(span().class("placeholder").child("Evaluate expression"));
        } else {
            input = input.child(self.debug.console_input.clone());
        }
        if focused {
            input = input.child(span().class("caret").child(""));
        }
        let row_class = if focused {
            "debug-console-input-row focus"
        } else {
            "debug-console-input-row"
        };
        let row = div()
            .id("debug-console-input-row")
            .class(row_class)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::DebugConsole;
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .child(span().class("debug-console-prompt").child(">"))
            .child(input);
        div()
            .id("panel-body")
            .class("panel-body debug-console")
            .child(lines)
            .child(row)
    }

    // ---- render: toolbar ----------------------------------------------------

    fn debug_tool_button(
        id: &'static str,
        icon: &'static str,
        title: &'static str,
        enabled: bool,
        action: impl Fn(&mut Workbench, &mut Window, &mut Context<Workbench>) + 'static,
        cx: &mut Context<Workbench>,
    ) -> Div {
        let mut button = div()
            .id(id)
            .class(if enabled {
                "debug-tool-btn"
            } else {
                "debug-tool-btn disabled"
            })
            .title(title)
            .child(img().src(icon).w(px(16.0)).h(px(16.0)));
        if enabled {
            button = button.on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                action(this, window, cx);
                cx.notify();
            }));
        }
        button
    }

    pub(crate) fn render_debug_toolbar(&mut self, cx: &mut Context<Self>) -> Div {
        let stopped = self.debug.is_stopped();
        let running = self.debug.is_running();
        let mut bar = div()
            .id("debug-toolbar")
            .class("debug-toolbar")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().class("debug-drag-handle").child("⋮⋮"));
        if stopped {
            bar = bar.child(Self::debug_tool_button(
                "debug-continue",
                "assets/icons/debug-continue.svg",
                "Continue (F5)",
                true,
                |this, _, cx| this.debug_continue(cx),
                cx,
            ));
        } else {
            bar = bar.child(Self::debug_tool_button(
                "debug-pause",
                "assets/icons/debug-pause.svg",
                "Pause (F6)",
                running,
                |this, _, cx| this.debug_pause(cx),
                cx,
            ));
        }
        bar = bar
            .child(Self::debug_tool_button(
                "debug-step-over",
                "assets/icons/debug-step-over.svg",
                "Step Over (F10)",
                stopped,
                |this, _, cx| this.debug_step_over(cx),
                cx,
            ))
            .child(Self::debug_tool_button(
                "debug-step-into",
                "assets/icons/debug-step-into.svg",
                "Step Into (F11)",
                stopped,
                |this, _, cx| this.debug_step_into(cx),
                cx,
            ))
            .child(Self::debug_tool_button(
                "debug-step-out",
                "assets/icons/debug-step-out.svg",
                "Step Out (Shift+F11)",
                stopped,
                |this, _, cx| this.debug_step_out(cx),
                cx,
            ))
            .child(Self::debug_tool_button(
                "debug-restart",
                "assets/icons/debug-restart.svg",
                "Restart (Ctrl+Shift+F5)",
                true,
                |this, _, cx| this.debug_restart(cx),
                cx,
            ))
            .child(Self::debug_tool_button(
                "debug-stop",
                "assets/icons/debug-stop.svg",
                "Stop (Shift+F5)",
                true,
                |this, _, cx| this.debug_stop(cx),
                cx,
            ));
        bar
    }

    // ---- render: Run and Debug side bar ------------------------------------

    fn debug_section_header(
        id: &'static str,
        title: &str,
        expanded: bool,
        count: Option<usize>,
        toggle: fn(&mut DebugState),
        cx: &mut Context<Workbench>,
    ) -> Div {
        let chevron = if expanded {
            "assets/icons/chevron-down.svg"
        } else {
            "assets/icons/chevron-right.svg"
        };
        let label = match count {
            Some(count) => format!("{title} {count}"),
            None => title.to_string(),
        };
        div()
            .id(id)
            .class("debug-section-header")
            .on_click(cx.listener(move |this, _, _, cx| {
                toggle(&mut this.debug);
                cx.notify();
            }))
            .child(div().class("chevron").child(img().src(chevron)))
            .child(span().class("debug-section-title").child(label))
    }

    pub(crate) fn render_debug_body(&mut self, cx: &mut Context<Self>) -> Div {
        if self.workspace.root.is_none() {
            return div().id("debug-scroll").class("sidebar-body").child(
                div()
                    .class("sidebar-empty")
                    .child("Open a folder to start debugging.")
                    .child(
                        div()
                            .id("debug-open-folder")
                            .class("btn")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.execute_command("file.open_folder", window, cx);
                            }))
                            .child("Open Folder"),
                    ),
            );
        }
        let config_name = self
            .debug
            .selected_config()
            .map(|config| config.name.clone())
            .unwrap_or_else(|| "No Configurations".to_string());
        let config_class = if self.debug.selected_config().is_some() {
            "debug-config-select"
        } else {
            "debug-config-select empty"
        };
        let select = div()
            .id("debug-config-select")
            .class(config_class)
            .title("Select Debug Configuration")
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.debug_open_config_palette();
                cx.notify();
            }))
            .child(span().class("debug-config-name").child(config_name))
            .child(span().class("debug-config-caret").child("▾"));
        let gear = div()
            .id("debug-config-gear")
            .class("debug-icon-btn")
            .title("Open launch.json")
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.debug_open_launch_json(cx);
                cx.notify();
            }))
            .child(
                img()
                    .src("assets/icons/settings.svg")
                    .w(px(15.0))
                    .h(px(15.0)),
            );
        let play_class = if self.debug.configs.is_empty() || self.debug.is_active() {
            "debug-play-btn disabled"
        } else {
            "debug-play-btn"
        };
        let play = div()
            .id("debug-start")
            .class(play_class)
            .title("Start Debugging (F5)")
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.debug_start(cx);
                cx.notify();
            }))
            .child(
                img()
                    .src("assets/icons/debug-continue.svg")
                    .w(px(15.0))
                    .h(px(15.0)),
            );
        let mut body = div().id("debug-scroll").class("sidebar-body debug-sidebar");
        body = body.child(
            div()
                .class("debug-config-row")
                .child(select)
                .child(gear)
                .child(play),
        );
        if let Some(error) = self.debug.configs_error.clone() {
            body = body.child(div().class("debug-error").child(error));
        }
        if self.debug.configs.is_empty() && self.debug.configs_error.is_none() {
            let mut hint = div().class("debug-hint");
            hint = hint.child("To customize Run and Debug ");
            hint = hint.child(
                div()
                    .id("debug-create-launch")
                    .class("debug-link")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.debug_create_launch_json(cx);
                        cx.notify();
                    }))
                    .child("create a launch.json file."),
            );
            if self.debug.is_active() {
                hint = hint.child(
                    div()
                        .class("debug-hint-sub")
                        .child(self.debug.status_text()),
                );
            }
            body = body.child(hint);
        }
        body = body.child(self.render_debug_breakpoints(cx));
        if self.debug.is_active() || !self.debug.frames.is_empty() {
            body = body.child(self.render_debug_call_stack(cx));
            body = body.child(self.render_debug_variables(cx));
        }
        body = body.child(self.render_debug_watch(cx));
        body
    }

    fn render_debug_breakpoints(&mut self, cx: &mut Context<Self>) -> Div {
        let mut section = div()
            .class("debug-section")
            .child(Self::debug_section_header(
                "debug-breakpoints-header",
                "Breakpoints",
                self.debug.show_breakpoints,
                Some(self.debug.breakpoints.len()),
                toggle_breakpoints_section,
                cx,
            ));
        if !self.debug.show_breakpoints {
            return section;
        }
        let breakpoints = self.debug.breakpoints.all();
        if breakpoints.is_empty() {
            return section.child(
                div()
                    .class("debug-empty")
                    .child("No breakpoints. Press F9 or click the gutter to add one."),
            );
        }
        let session_live = self.debug.is_active();
        for (i, bp) in breakpoints.into_iter().enumerate() {
            let file_name = bp
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| bp.path.display().to_string());
            let rel = self.rel_path(&bp.path);
            let line = bp.line;
            let path_row = bp.path.clone();
            let path_toggle = bp.path.clone();
            let path_remove = bp.path.clone();
            let check_class = if bp.enabled {
                "debug-checkbox checked"
            } else {
                "debug-checkbox"
            };
            let dot_class = if !bp.enabled {
                "breakpoint-dot muted"
            } else if session_live && !bp.verified {
                "breakpoint-dot unverified"
            } else {
                "breakpoint-dot"
            };
            let check_mark = if bp.enabled { "✓" } else { "" };
            let row = div()
                .id(format!("bp-row-{i}"))
                .class("debug-bp-row")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.load_file(&path_row);
                    if let Some(open) = this.active_doc_mut() {
                        let line = line.min(open.doc.line_count().saturating_sub(1));
                        open.doc.set_cursor(Position::new(line, 0), false);
                    }
                    this.ensure_cursor_visible();
                    this.focus = FocusArea::Editor;
                    cx.notify();
                }))
                .child(
                    div()
                        .id(format!("bp-toggle-{i}"))
                        .class(check_class)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.debug_toggle_breakpoint_enabled(&path_toggle, line, cx);
                            cx.notify();
                        }))
                        .child(check_mark),
                )
                .child(
                    div()
                        .class("debug-bp-body")
                        .child(
                            div()
                                .class("debug-bp-top")
                                .child(div().class(dot_class))
                                .child(span().class("debug-bp-file").child(file_name))
                                .child(
                                    span()
                                        .class("debug-bp-line")
                                        .child(format!("Line {}", line + 1)),
                                ),
                        )
                        .child(div().class("debug-bp-path").child(rel)),
                )
                .child(
                    div()
                        .id(format!("bp-remove-{i}"))
                        .class("debug-row-action")
                        .title("Remove Breakpoint")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.debug_remove_breakpoint(&path_remove, line, cx);
                            cx.notify();
                        }))
                        .child("×"),
                );
            section = section.child(row);
        }
        section
    }

    fn render_debug_call_stack(&mut self, cx: &mut Context<Self>) -> Div {
        let mut section = div()
            .class("debug-section")
            .child(Self::debug_section_header(
                "debug-call-stack-header",
                "Call Stack",
                self.debug.show_call_stack,
                Some(self.debug.frames.len()),
                toggle_call_stack_section,
                cx,
            ));
        if !self.debug.show_call_stack {
            return section;
        }
        if !self.debug.is_stopped() {
            let threads = self.debug.threads.clone();
            if threads.is_empty() {
                return section.child(div().class("debug-empty").child(
                    if self.debug.phase == DebugPhase::Starting {
                        "Starting debug adapter…"
                    } else {
                        "Running…"
                    },
                ));
            }
            for (i, thread) in threads.into_iter().enumerate() {
                section = section.child(
                    div()
                        .id(format!("debug-thread-{i}"))
                        .class("debug-thread-row")
                        .child(span().class("debug-thread-icon").child("▸"))
                        .child(thread.name),
                );
            }
            return section;
        }
        if self.debug.frames.is_empty() {
            return section.child(div().class("debug-empty").child("Not paused."));
        }
        let frames = self.debug.frames.clone();
        let selected = self.debug.selected_frame;
        for (i, frame) in frames.into_iter().enumerate() {
            let location = match &frame.source {
                Some(path) => format!("{}:{}", self.rel_path(path), frame.line + 1),
                None => format!("line {}", frame.line + 1),
            };
            let class = if i == selected {
                "debug-frame selected"
            } else {
                "debug-frame"
            };
            section = section.child(
                div()
                    .id(format!("debug-frame-{i}"))
                    .class(class)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.debug_select_frame(i, cx);
                        cx.notify();
                    }))
                    .child(div().class("debug-frame-name").child(frame.name))
                    .child(div().class("debug-frame-location").child(location)),
            );
        }
        section
    }

    fn render_debug_variables(&mut self, cx: &mut Context<Self>) -> Div {
        let mut section = div()
            .class("debug-section")
            .child(Self::debug_section_header(
                "debug-variables-header",
                "Variables",
                self.debug.show_variables,
                None,
                toggle_variables_section,
                cx,
            ));
        if !self.debug.show_variables {
            return section;
        }
        if !self.debug.is_stopped() {
            return section.child(div().class("debug-empty").child("Not paused."));
        }
        if self.debug.scopes.is_empty() {
            return section.child(div().class("debug-empty").child("No variables available."));
        }
        let scopes = self.debug.scopes.clone();
        for (si, scope) in scopes.iter().enumerate() {
            section = section.child(
                div()
                    .id(format!("debug-scope-{si}"))
                    .class("debug-scope-name")
                    .child(scope.name.clone()),
            );
            if scope.variables.is_empty() {
                let hint = if scope.variables_reference > 0 {
                    "Loading…"
                } else {
                    "(empty)"
                };
                section = section.child(div().class("debug-empty debug-indent").child(hint));
                continue;
            }
            for (vi, variable) in scope.variables.iter().enumerate() {
                let mut value = span()
                    .class("debug-var-value")
                    .child(variable.value.clone());
                if let Some(type_name) = &variable.type_name {
                    value = value.child(
                        span()
                            .class("debug-var-type")
                            .child(format!(" {type_name}")),
                    );
                }
                section = section.child(
                    div()
                        .id(format!("var-{si}-{vi}"))
                        .class("debug-var-row")
                        .child(span().class("debug-var-name").child(variable.name.clone()))
                        .child(span().class("debug-var-eq").child("="))
                        .child(value),
                );
            }
        }
        section
    }

    fn render_debug_watch(&mut self, cx: &mut Context<Self>) -> Div {
        let mut section = div().class("debug-section").child(
            div()
                .class("debug-section-top")
                .child(Self::debug_section_header(
                    "debug-watch-header",
                    "Watch",
                    self.debug.show_watch,
                    Some(self.debug.watch.len()),
                    toggle_watch_section,
                    cx,
                ))
                .child(
                    div()
                        .id("debug-watch-add")
                        .class("debug-row-action debug-watch-add")
                        .title("Add Watch Expression")
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.debug_prompt_add_watch();
                            cx.notify();
                        }))
                        .child("+"),
                ),
        );
        if !self.debug.show_watch {
            return section;
        }
        if self.debug.watch.is_empty() {
            return section.child(
                div()
                    .class("debug-empty")
                    .child("Add a watch expression to evaluate it while debugging."),
            );
        }
        let watch = self.debug.watch.clone();
        let stopped = self.debug.is_stopped();
        let active = self.debug.is_active();
        for (i, entry) in watch.into_iter().enumerate() {
            let (value, value_class) = match &entry.value {
                Some(value) if entry.error => (value.clone(), "debug-watch-value error"),
                Some(value) => (value.clone(), "debug-watch-value"),
                None if stopped => ("not available".to_string(), "debug-watch-value dim"),
                None if active => ("—".to_string(), "debug-watch-value dim"),
                None => ("".to_string(), "debug-watch-value dim"),
            };
            section = section.child(
                div()
                    .id(format!("watch-row-{i}"))
                    .class("debug-watch-row")
                    .child(span().class("debug-watch-expr").child(entry.expression))
                    .child(span().class("debug-watch-eq").child("="))
                    .child(span().class(value_class).child(value))
                    .child(
                        div()
                            .id(format!("watch-remove-{i}"))
                            .class("debug-row-action")
                            .title("Remove Watch Expression")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.debug_remove_watch(i, cx);
                                cx.notify();
                            }))
                            .child("×"),
                    ),
            );
        }
        section
    }
}
