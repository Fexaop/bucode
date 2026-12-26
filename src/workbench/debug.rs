//! Workbench side of the debugger: launch configuration lifecycle, Debug
//! Adapter Protocol session state, breakpoints, stepping, the Run and Debug
//! sidebar, the debug toolbar and the Debug Console panel.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use blenderui::prelude::*;
use serde_json::{Value, json};

use crate::model::debug::{
    Breakpoint, DapFrame, DebugStatus, LaunchConfig, load_launch_configs, normalize_path,
    resolve_config,
};
use crate::model::document::Position;
use crate::services::dap::{
    AdapterSpec, DapCallback, DapClient, DapEvent, DapRequestTag, initialize_args,
    parse_breakpoints, parse_capabilities, parse_evaluate, parse_scopes, parse_stack_frames,
    parse_threads, parse_variables, set_breakpoints_args,
};
use crate::services::lsp::command_available;

use super::{
    BreakpointField, BreakpointMenuState, DebugInputState, DebugInputTarget, FocusArea, LINE_H,
    Overlay, PanelTab, SidebarView, Workbench,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DebugStep {
    Over,
    Into,
    Out,
}

const DEFAULT_LAUNCH_JSON: &str = r#"{
    // Use IntelliSense to learn about possible attributes.
    // Hover to view descriptions of existing attributes.
    "version": "0.2.0",
    "configurations": [
        {
            "name": "Run current file",
            "type": "python",
            "request": "launch",
            "program": "${file}",
            "cwd": "${workspaceFolder}"
        }
    ]
}
"#;

impl Workbench {
    // ---- launch configuration / session lifecycle --------------------------

    pub(super) fn refresh_launch_configs(&mut self) {
        let result = match self.workspace.root.as_deref() {
            Some(root) => load_launch_configs(root),
            None => Ok(Vec::new()),
        };
        match result {
            Ok(list) => {
                self.launch_configs = list;
                self.launch_error = None;
                if self.launch_configs.is_empty() {
                    self.debug.selected_config = 0;
                } else if self.debug.selected_config >= self.launch_configs.len() {
                    self.debug.selected_config = self.launch_configs.len() - 1;
                }
            }
            Err(error) => {
                self.launch_configs.clear();
                self.launch_error = Some(error);
            }
        }
    }

    pub(super) fn debug_open_launch(&mut self) {
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Open a folder first".into());
            return;
        };
        let path = root.join(".vscode").join("launch.json");
        if !path.exists() {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&path, DEFAULT_LAUNCH_JSON);
        }
        self.refresh_launch_configs();
        self.load_file(&path);
        self.status_message = Some("Opened .vscode/launch.json".into());
    }

    pub(super) fn debug_start(&mut self, cx: &mut Context<Self>) {
        match self.debug.status {
            DebugStatus::Stopped => self.debug_continue(cx),
            DebugStatus::Running | DebugStatus::Starting => {
                self.status_message = Some("Debug session already running".into());
            }
            _ => self.debug_start_selected(cx),
        }
    }

    pub(super) fn debug_start_selected(&mut self, cx: &mut Context<Self>) {
        if self.launch_configs.is_empty() {
            self.refresh_launch_configs();
        }
        let idx = self
            .debug
            .selected_config
            .min(self.launch_configs.len().saturating_sub(1));
        let Some(config) = self.launch_configs.get(idx).cloned() else {
            self.status_message =
                Some("No launch configuration found — open .vscode/launch.json to add one".into());
            return;
        };
        self.debug.selected_config = idx;
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|o| o.doc.path.clone());
        let resolved = resolve_config(&config, root.as_deref(), active_file.as_deref());
        self.debug_launch_resolved(resolved, cx);
    }

    /// Start a debug session with an already-variable-resolved configuration.
    pub(super) fn debug_launch_resolved(&mut self, config: LaunchConfig, cx: &mut Context<Self>) {
        if self.debug_client.is_some() {
            if let Some(client) = self.debug_client.take() {
                client.shutdown();
            }
        }
        self.debug_generation = self.debug_generation.wrapping_add(1);
        let generation = self.debug_generation;
        let adapter_id = config.kind.clone();
        let need_eval = self.debug.supports_evaluate;
        let config_name = config.name.clone();
        self.debug.reset_session();
        self.debug.console.clear();
        for bp in &mut self.debug.breakpoints {
            bp.verified = false;
        }
        self.debug.supports_evaluate = need_eval;
        self.debug.status = DebugStatus::Starting;
        self.debug.config_name = Some(config_name.clone());
        self.debug_config = Some(config);
        self.debug_initialized = false;
        self.debug_client = None;
        // Show the Debug Console while debugging, like VS Code.
        self.panel_visible = true;
        self.panel_tab = PanelTab::DebugConsole;
        self.status_message = Some(format!("Starting debug session: {config_name}"));

        let Some(command) = self.settings.debug_adapters.get(&adapter_id).cloned() else {
            self.debug.status = DebugStatus::Inactive;
            self.debug.config_name = None;
            self.debug_config = None;
            let msg = format!(
                "No debug adapter configured for \"{adapter_id}\". Add it to bucode.debugAdapters."
            );
            self.debug.push_console(msg.clone());
            self.status_message = Some(msg);
            return;
        };
        if command.is_empty() || !command_available(&command[0]) {
            self.debug.status = DebugStatus::Inactive;
            self.debug.config_name = None;
            self.debug_config = None;
            let msg = format!(
                "Debug adapter \"{}\" was not found in PATH. Check bucode.debugAdapters.",
                command.first().cloned().unwrap_or_default()
            );
            self.debug.push_console(msg.clone());
            self.status_message = Some(msg);
            return;
        }
        let spec = AdapterSpec {
            command,
            adapter_id,
            cwd: self
                .workspace
                .root
                .clone(),
        };
        self.debug.push_console(format!("Starting debug session: {config_name}"));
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
        let cb = callback.clone();
        let _ = thread::Builder::new()
            .name("bucode-dap-start".into())
            .spawn(move || match DapClient::start(&spec, cb.clone()) {
                Ok(client) => cb(DapEvent::Started { client }),
                Err(error) => cb(DapEvent::Failed { error }),
            });
    }

    fn end_debug_session(&mut self) {
        if let Some(client) = self.debug_client.take() {
            client.shutdown();
        }
        self.debug_initialized = false;
        self.debug_config = None;
        self.debug.reset_session();
    }

    fn debug_fail(&mut self, message: String) {
        self.debug.push_console(message.clone());
        self.status_message = Some(message);
        self.end_debug_session();
    }

    pub(super) fn debug_stop(&mut self, _cx: &mut Context<Self>) {
        if !self.debug.is_active() {
            return;
        }
        if let Some(client) = self.debug_client.clone() {
            client.request(
                "disconnect",
                json!({ "restart": false, "terminateDebuggee": true }),
                DapRequestTag::Disconnect,
            );
        }
        self.debug.push_console("Debug session stopped".into());
        self.debug_generation = self.debug_generation.wrapping_add(1);
        self.end_debug_session();
        self.status_message = Some("Debug session stopped".into());
    }

    pub(super) fn debug_restart(&mut self, cx: &mut Context<Self>) {
        let previous = self.debug_config.clone().filter(|_| self.debug.is_active());
        if let Some(config) = previous {
            if let Some(client) = self.debug_client.take() {
                client.shutdown();
            }
            self.debug_generation = self.debug_generation.wrapping_add(1);
            self.debug_initialized = false;
            self.debug.reset_session();
            self.debug_launch_resolved(config, cx);
        } else {
            self.debug_start_selected(cx);
        }
    }

    pub(super) fn debug_pause(&mut self, _cx: &mut Context<Self>) {
        if self.debug.status != DebugStatus::Running {
            return;
        }
        let Some(client) = self.debug_client.clone() else {
            return;
        };
        let thread_id = self.debug.thread_id.unwrap_or(1);
        client.request(
            "pause",
            json!({ "threadId": thread_id }),
            DapRequestTag::Pause { thread_id },
        );
        self.status_message = Some("Debug: pausing…".into());
    }

    pub(super) fn debug_continue(&mut self, _cx: &mut Context<Self>) {
        if self.debug.status != DebugStatus::Stopped {
            return;
        }
        let Some(client) = self.debug_client.clone() else {
            return;
        };
        let thread_id = self.debug.thread_id.unwrap_or(1);
        client.request(
            "continue",
            json!({ "threadId": thread_id }),
            DapRequestTag::Continue { thread_id },
        );
        self.debug.status = DebugStatus::Running;
        self.debug.clear_stopped_state();
        self.status_message = Some("Debug: running".into());
    }

    pub(super) fn debug_step(&mut self, step: DebugStep, _cx: &mut Context<Self>) {
        if self.debug.status != DebugStatus::Stopped {
            return;
        }
        let Some(client) = self.debug_client.clone() else {
            return;
        };
        let thread_id = self.debug.thread_id.unwrap_or(1);
        let (command, tag) = match step {
            DebugStep::Over => ("next", DapRequestTag::Next { thread_id }),
            DebugStep::Into => ("stepIn", DapRequestTag::StepIn { thread_id }),
            DebugStep::Out => ("stepOut", DapRequestTag::StepOut { thread_id }),
        };
        client.request(command, json!({ "threadId": thread_id }), tag);
        self.debug.status = DebugStatus::Running;
        self.debug.clear_stopped_state();
        self.status_message = Some(match step {
            DebugStep::Over => "Debug: stepping over".into(),
            DebugStep::Into => "Debug: stepping into".into(),
            DebugStep::Out => "Debug: stepping out".into(),
        });
    }

    // ---- breakpoints -------------------------------------------------------

    pub(super) fn debug_toggle_breakpoint(&mut self, _cx: &mut Context<Self>) {
        let Some(idx) = self.active else {
            return;
        };
        let Some(path) = self.docs[idx].doc.path.clone() else {
            self.status_message = Some("Cannot set a breakpoint in an untitled file".into());
            return;
        };
        let line = self.docs[idx].doc.cursor().line;
        let now_set = self.debug.toggle_breakpoint(&path, line);
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        self.status_message = Some(if now_set {
            format!("Breakpoint added at {name}:{}", line + 1)
        } else {
            format!("Breakpoint removed at {name}:{}", line + 1)
        });
        if self.debug_initialized {
            self.debug_sync_breakpoints_for_path(&path);
        }
    }

    fn debug_breakpoint_payload(&self, bp: &Breakpoint) -> Breakpoint {
        let mut out = bp.clone();
        if !self.debug.supports_conditional_breakpoints {
            out.condition = None;
        }
        if !self.debug.supports_hit_conditional_breakpoints {
            out.hit_condition = None;
        }
        if !self.debug.supports_log_points {
            out.log_message = None;
        }
        out
    }

    fn debug_breakpoints_for_path(&self, path: &Path) -> Vec<Breakpoint> {
        let key = normalize_path(path);
        self.debug
            .breakpoints
            .iter()
            .filter(|b| normalize_path(&b.path) == key)
            .map(|b| self.debug_breakpoint_payload(b))
            .collect()
    }

    pub(super) fn debug_sync_breakpoints_for_path(&self, path: &Path) {
        let Some(client) = self.debug_client.clone() else {
            return;
        };
        let breakpoints = self.debug_breakpoints_for_path(path);
        client.request(
            "setBreakpoints",
            set_breakpoints_args(path, &breakpoints),
            DapRequestTag::SetBreakpoints(path.to_path_buf()),
        );
    }

    fn debug_request_all_breakpoints(&self) {
        let Some(client) = self.debug_client.clone() else {
            return;
        };
        // Group by normalized path, preserving a representative path.
        let mut groups: std::collections::BTreeMap<PathBuf, (PathBuf, Vec<Breakpoint>)> =
            std::collections::BTreeMap::new();
        for bp in &self.debug.breakpoints {
            let key = normalize_path(&bp.path);
            let entry = groups
                .entry(key)
                .or_insert_with(|| (bp.path.clone(), Vec::new()));
            entry.1.push(self.debug_breakpoint_payload(bp));
        }
        for (_, (path, breakpoints)) in groups {
            client.request(
                "setBreakpoints",
                set_breakpoints_args(&path, &breakpoints),
                DapRequestTag::SetBreakpoints(path),
            );
        }
    }

    pub(super) fn debug_open_breakpoint_field_prompt(
        &mut self,
        path: PathBuf,
        line: usize,
        field: BreakpointField,
    ) {
        self.debug_bp_menu = None;
        let existing = self.debug.breakpoint(&path, line);
        let (title, value) = match field {
            BreakpointField::Condition => (
                "Edit Breakpoint Condition",
                existing.and_then(|b| b.condition.clone()).unwrap_or_default(),
            ),
            BreakpointField::HitCondition => (
                "Edit Breakpoint Hit Count",
                existing
                    .and_then(|b| b.hit_condition.clone())
                    .unwrap_or_default(),
            ),
            BreakpointField::LogMessage => (
                "Edit Breakpoint Log Message",
                existing
                    .and_then(|b| b.log_message.clone())
                    .unwrap_or_default(),
            ),
        };
        self.overlay = Overlay::DebugInput(DebugInputState {
            title: title.to_string(),
            value,
            target: DebugInputTarget::BreakpointField { path, line, field },
        });
        self.focus = FocusArea::Input;
    }

    pub(super) fn submit_debug_input(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Overlay::DebugInput(state) = std::mem::replace(&mut self.overlay, Overlay::None) else {
            return;
        };
        self.focus = FocusArea::Editor;
        match state.target {
            DebugInputTarget::AddWatch => {
                if self.debug.add_watch(&state.value) {
                    let expr = state.value.trim().to_string();
                    self.status_message = Some(format!("Added watch expression: {expr}"));
                    self.debug_evaluate_watches();
                }
            }
            DebugInputTarget::BreakpointField { path, line, field } => {
                let field_name = match field {
                    BreakpointField::Condition => {
                        self.debug
                            .set_breakpoint_condition(&path, line, &state.value);
                        "condition"
                    }
                    BreakpointField::HitCondition => {
                        self.debug
                            .set_breakpoint_hit_condition(&path, line, &state.value);
                        "hit count"
                    }
                    BreakpointField::LogMessage => {
                        self.debug
                            .set_breakpoint_log_message(&path, line, &state.value);
                        "log message"
                    }
                };
                if self.debug_initialized {
                    self.debug_sync_breakpoints_for_path(&path);
                }
                self.status_message =
                    Some(format!("Updated breakpoint {field_name} at line {}", line + 1));
            }
        }
        cx.notify();
    }

    pub(super) fn debug_add_watch_prompt(&mut self) {
        self.overlay = Overlay::DebugInput(DebugInputState {
            title: "Add Watch Expression".into(),
            value: String::new(),
            target: DebugInputTarget::AddWatch,
        });
        self.focus = FocusArea::Input;
    }

    pub(super) fn debug_evaluate_watches(&mut self) {
        if self.debug.status != DebugStatus::Stopped {
            return;
        }
        let Some(client) = self.debug_client.clone() else {
            return;
        };
        let frame_id = self
            .debug
            .frames
            .get(self.debug.selected_frame)
            .map(|f| f.id);
        let watches: Vec<(usize, String)> = self
            .debug
            .watches
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.expression.is_empty())
            .map(|(i, w)| (i, w.expression.clone()))
            .collect();
        for (index, expression) in watches {
            let mut args = json!({ "expression": expression, "context": "watch" });
            if let Some(id) = frame_id {
                args["frameId"] = json!(id);
            }
            client.request(
                "evaluate",
                args,
                DapRequestTag::EvaluateWatch { index, expression },
            );
        }
    }

    fn debug_remove_breakpoint(&mut self, path: &Path, line: usize) {
        self.debug.remove_breakpoint(path, line);
        if self.debug_initialized {
            self.debug_sync_breakpoints_for_path(path);
        }
        self.status_message = Some(format!("Breakpoint removed at line {}", line + 1));
    }

    // ---- console / frames / navigation ------------------------------------

    pub(super) fn debug_evaluate(&mut self, _cx: &mut Context<Self>) {
        let input = self.debug.console_input.trim().to_string();
        if input.is_empty() {
            return;
        }
        self.debug.console_input.clear();
        self.debug.push_console(format!("> {input}"));
        let Some(client) = self.debug_client.clone() else {
            self.debug.push_console("No active debug session".into());
            return;
        };
        let frame_id = self
            .debug
            .frames
            .get(self.debug.selected_frame)
            .map(|f| f.id);
        let mut args = json!({ "expression": input, "context": "repl" });
        if let Some(id) = frame_id {
            args["frameId"] = json!(id);
        }
        client.request("evaluate", args, DapRequestTag::Evaluate);
    }

    pub(super) fn debug_console_key(&mut self, e: &KeyDownEvent, cx: &mut Context<Self>) {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers;
        match key {
            "Escape" => {
                self.focus = FocusArea::Editor;
            }
            "Return" | "KP_Enter" => {
                self.debug_evaluate(cx);
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    super::delete_word_backward(&mut self.debug.console_input);
                } else {
                    self.debug.console_input.pop();
                }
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

    pub(super) fn debug_select_frame(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.debug.frames.len() {
            return;
        }
        self.debug.selected_frame = index;
        let frame = self.debug.frames[index].clone();
        if let Some(path) = &frame.source_path {
            self.debug.current_line = Some((path.clone(), frame.line));
        }
        self.debug.scopes.clear();
        self.debug.variables.clear();
        self.debug.variables_by_ref.clear();
        self.debug_reveal_location(&frame);
        if self.debug.status == DebugStatus::Stopped {
            if let Some(client) = self.debug_client.clone() {
                client.request(
                    "scopes",
                    json!({ "frameId": frame.id }),
                    DapRequestTag::Scopes { frame_id: frame.id },
                );
            }
            self.debug_evaluate_watches();
        }
        cx.notify();
    }

    fn debug_reveal_location(&mut self, frame: &DapFrame) {
        let Some(path) = frame.source_path.clone() else {
            return;
        };
        let key = normalize_path(&path);
        let existing = self
            .docs
            .iter()
            .position(|o| o.doc.path.as_ref().is_some_and(|p| normalize_path(p) == key));
        let was_debug_console = self.focus == FocusArea::DebugConsole;
        match existing {
            Some(idx) => {
                if self.active != Some(idx) {
                    self.activate_doc(idx);
                }
            }
            None => {
                if path.is_file() {
                    self.load_file(&path);
                } else {
                    return;
                }
            }
        }
        if let Some(idx) = self.active {
            if self.docs[idx]
                .doc
                .path
                .as_ref()
                .is_some_and(|p| normalize_path(p) == key)
            {
                let line_count = self.docs[idx].doc.line_count();
                let line = frame.line.min(line_count.saturating_sub(1));
                let col = frame.column.min(self.docs[idx].doc.line_len(line));
                self.docs[idx]
                    .doc
                    .set_cursor(Position::new(line, col), false);
                self.docs[idx].scroll_y =
                    (line as f32 * LINE_H - self.geom.vp_h * 0.35).max(0.0);
                self.clamp_scroll();
                self.ensure_cursor_visible();
            }
        }
        if was_debug_console || self.focus == FocusArea::DebugConsole {
            self.focus = FocusArea::DebugConsole;
        }
    }

    fn debug_open_location(&mut self, path: &Path, line: usize) {
        let key = normalize_path(path);
        let existing = self
            .docs
            .iter()
            .position(|o| o.doc.path.as_ref().is_some_and(|p| normalize_path(p) == key));
        match existing {
            Some(idx) => self.activate_doc(idx),
            None => {
                if path.is_file() {
                    self.load_file(path);
                } else {
                    self.status_message = Some(format!("File not found: {}", path.display()));
                    return;
                }
            }
        }
        if let Some(idx) = self.active {
            let line = line.min(self.docs[idx].doc.line_count().saturating_sub(1));
            self.docs[idx]
                .doc
                .set_cursor(Position::new(line, 0), false);
            self.docs[idx].scroll_y = (line as f32 * LINE_H - 80.0).max(0.0);
            self.clamp_scroll();
            self.ensure_cursor_visible();
        }
        self.focus = FocusArea::Editor;
    }

    // ---- DAP events --------------------------------------------------------

    pub(super) fn on_dap_event(&mut self, generation: u64, event: DapEvent) {
        if generation != self.debug_generation {
            return;
        }
        match event {
            DapEvent::Started { client } => {
                self.debug_client = Some(client.clone());
                let adapter_id = self
                    .debug_config
                    .as_ref()
                    .map(|c| c.kind.clone())
                    .unwrap_or_default();
                client.request(
                    "initialize",
                    initialize_args(&adapter_id),
                    DapRequestTag::Initialize,
                );
            }
            DapEvent::Failed { error } => {
                self.debug_fail(format!("Debug adapter failed to start: {error}"));
            }
            DapEvent::Initialized => {
                self.debug_initialized = true;
                self.debug_request_all_breakpoints();
                if self.debug.supports_configuration_done {
                    if let Some(client) = self.debug_client.clone() {
                        client.request(
                            "configurationDone",
                            json!({}),
                            DapRequestTag::ConfigurationDone,
                        );
                    }
                }
            }
            DapEvent::Response { tag, result } => self.on_dap_response(tag, result),
            DapEvent::Stopped {
                reason,
                thread_id,
                description,
                text,
            } => {
                if !self.debug.status.is_active() {
                    return;
                }
                self.debug.clear_stopped_state();
                if let Some(id) = thread_id {
                    self.debug.thread_id = Some(id);
                }
                self.debug.status = DebugStatus::Stopped;
                let reason_text = description
                    .or(text)
                    .unwrap_or_else(|| format!("Paused on {reason}"));
                self.debug.stop_reason = Some(reason.clone());
                self.debug.push_console(reason_text);
                self.status_message = Some(format!("Debug: paused ({reason})"));
                if let Some(client) = self.debug_client.clone() {
                    client.request("threads", json!({}), DapRequestTag::Threads);
                }
            }
            DapEvent::Continued { thread_id } => {
                if self.debug.status.is_active() {
                    if let Some(id) = thread_id {
                        self.debug.thread_id = Some(id);
                    }
                    self.debug.status = DebugStatus::Running;
                    self.debug.clear_stopped_state();
                }
            }
            DapEvent::Output { category, text } => {
                if category == "telemetry" || text.is_empty() {
                    return;
                }
                let mut parts: Vec<&str> = text.split('\n').collect();
                if parts.last() == Some(&"") {
                    parts.pop();
                }
                if parts.is_empty() {
                    self.debug.push_console(text.trim_end_matches('\n').to_string());
                } else {
                    for part in parts {
                        self.debug
                            .push_console(part.trim_end_matches('\r').to_string());
                    }
                }
            }
            DapEvent::Terminated => {
                if self.debug_client.is_some() || self.debug.status.is_active() {
                    self.debug.push_console("Debug session terminated".into());
                    self.status_message = Some("Debug session terminated".into());
                    self.end_debug_session();
                }
            }
            DapEvent::Exited { code } => {
                if self.debug_client.is_some() || self.debug.status.is_active() {
                    self.debug
                        .push_console(format!("Process exited with code {code}"));
                    self.status_message = Some(format!("Debuggee exited with code {code}"));
                    self.end_debug_session();
                }
            }
            DapEvent::Breakpoint {
                reason: _,
                verified,
                line,
                message,
            } => {
                if let Some(message) = message {
                    self.debug.push_console(format!("Breakpoint: {message}"));
                }
                if let (Some(verified), Some(line)) = (verified, line) {
                    let line0 = line.saturating_sub(1) as usize;
                    if let Some(bp) = self
                        .debug
                        .breakpoints
                        .iter_mut()
                        .find(|b| b.line == line0)
                    {
                        bp.verified = verified;
                    }
                }
            }
            DapEvent::Log { message } => {
                if !message.is_empty() {
                    self.debug.push_console(message);
                }
            }
            DapEvent::ProcessExited { code } => {
                if self.debug_client.is_some()
                    && matches!(
                        self.debug.status,
                        DebugStatus::Starting | DebugStatus::Running | DebugStatus::Stopped
                    )
                {
                    match code {
                        Some(code) => self
                            .debug
                            .push_console(format!("Debug adapter exited with code {code}")),
                        None => self.debug.push_console("Debug adapter exited".into()),
                    }
                    self.status_message = Some("Debug adapter exited".into());
                    self.end_debug_session();
                }
            }
        }
    }

    fn on_dap_response(&mut self, tag: DapRequestTag, result: Result<Value, String>) {
        match tag {
            DapRequestTag::Initialize => match result {
                Ok(value) => {
                    let caps = parse_capabilities(&value);
                    self.debug.supports_evaluate = caps.supports_evaluate;
                    self.debug.supports_terminate = caps.supports_terminate;
                    self.debug.supports_configuration_done = caps.supports_configuration_done;
                    self.debug.supports_restart = caps.supports_restart;
                    self.debug.supports_conditional_breakpoints =
                        caps.supports_conditional_breakpoints;
                    self.debug.supports_hit_conditional_breakpoints =
                        caps.supports_hit_conditional_breakpoints;
                    self.debug.supports_log_points = caps.supports_log_points;
                    if let (Some(client), Some(config)) =
                        (self.debug_client.clone(), self.debug_config.clone())
                    {
                        let command = if config.request == "attach" {
                            "attach"
                        } else {
                            "launch"
                        };
                        client.request(command, config.raw.clone(), DapRequestTag::Launch);
                    }
                }
                Err(error) => self.debug_fail(format!("initialize failed: {error}")),
            },
            DapRequestTag::Launch => {
                if let Err(error) = result {
                    self.debug_fail(format!("launch request failed: {error}"));
                }
            }
            DapRequestTag::SetBreakpoints(path) => match result {
                Ok(value) => {
                    let results = parse_breakpoints(&value);
                    let key = normalize_path(&path);
                    let mut idx = 0usize;
                    let mut messages = Vec::new();
                    for bp in self
                        .debug
                        .breakpoints
                        .iter_mut()
                        .filter(|b| normalize_path(&b.path) == key)
                    {
                        if let Some(res) = results.get(idx) {
                            bp.verified = res.verified;
                            if let Some(message) = &res.message {
                                messages.push(message.clone());
                            }
                        } else {
                            bp.verified = false;
                        }
                        idx += 1;
                    }
                    for message in messages {
                        self.debug.push_console(format!("Breakpoint: {message}"));
                    }
                }
                Err(error) => {
                    self.debug
                        .push_console(format!("setBreakpoints failed: {error}"));
                }
            },
            DapRequestTag::ConfigurationDone => {
                if let Err(error) = result {
                    self.debug_fail(format!("configurationDone failed: {error}"));
                }
            }
            DapRequestTag::Threads => match result {
                Ok(value) => {
                    let threads = parse_threads(&value);
                    if let Some(id) = threads.first().copied() {
                        self.debug.thread_id = Some(id);
                        if self.debug.status == DebugStatus::Stopped {
                            if let Some(client) = self.debug_client.clone() {
                                client.request(
                                    "stackTrace",
                                    json!({ "threadId": id }),
                                    DapRequestTag::StackTrace { thread_id: id },
                                );
                            }
                        }
                    } else {
                        self.debug
                            .push_console("Debug adapter reported no threads".into());
                    }
                }
                Err(error) => self
                    .debug
                    .push_console(format!("threads request failed: {error}")),
            },
            DapRequestTag::StackTrace { thread_id: _ } => match result {
                Ok(value) => {
                    let frames = parse_stack_frames(&value);
                    self.debug.frames = frames;
                    self.debug.selected_frame = 0;
                    if let Some(frame) = self.debug.frames.first().cloned() {
                        if let Some(path) = &frame.source_path {
                            self.debug.current_line = Some((path.clone(), frame.line));
                        }
                        self.debug_reveal_location(&frame);
                        if let Some(client) = self.debug_client.clone() {
                            client.request(
                                "scopes",
                                json!({ "frameId": frame.id }),
                                DapRequestTag::Scopes { frame_id: frame.id },
                            );
                        }
                        self.debug_evaluate_watches();
                    }
                }
                Err(error) => self
                    .debug
                    .push_console(format!("stackTrace request failed: {error}")),
            },
            DapRequestTag::Scopes { frame_id } => match result {
                Ok(value) => {
                    let scopes = parse_scopes(&value);
                    self.debug.scopes = scopes.clone();
                    self.debug.variables.clear();
                    self.debug.variables_by_ref.clear();
                    if let Some(client) = self.debug_client.clone() {
                        for scope in scopes
                            .iter()
                            .filter(|s| s.variables_reference > 0)
                            .take(8)
                        {
                            client.request(
                                "variables",
                                json!({ "variablesReference": scope.variables_reference }),
                                DapRequestTag::Variables {
                                    variables_reference: scope.variables_reference,
                                    frame_id: Some(frame_id),
                                },
                            );
                        }
                    }
                }
                Err(error) => self
                    .debug
                    .push_console(format!("scopes request failed: {error}")),
            },
            DapRequestTag::Variables {
                variables_reference,
                frame_id,
            } => {
                let selected_id = self
                    .debug
                    .frames
                    .get(self.debug.selected_frame)
                    .map(|f| f.id);
                let matches = frame_id.is_none() || selected_id == frame_id;
                if matches {
                    match result {
                        Ok(value) => {
                            let vars = parse_variables(&value);
                            self.debug.variables_by_ref.insert(variables_reference, vars);
                            self.debug.rebuild_variables();
                        }
                        Err(error) => self
                            .debug
                            .push_console(format!("variables request failed: {error}")),
                    }
                }
            }
            DapRequestTag::Continue { .. }
            | DapRequestTag::Next { .. }
            | DapRequestTag::StepIn { .. }
            | DapRequestTag::StepOut { .. }
            | DapRequestTag::Pause { .. }
            | DapRequestTag::Restart => {
                if let Err(error) = result {
                    let message = format!("Debug request failed: {error}");
                    self.status_message = Some(message.clone());
                    self.debug.push_console(message);
                    if self.debug.status == DebugStatus::Running {
                        self.debug.status = DebugStatus::Stopped;
                    }
                }
            }
            DapRequestTag::Disconnect | DapRequestTag::SetExceptionBreakpoints => {}
            DapRequestTag::Evaluate => match result {
                Ok(value) => {
                    let text = parse_evaluate(&value);
                    if !text.is_empty() {
                        self.debug.push_console(text);
                    }
                }
                Err(error) => self
                    .debug
                    .push_console(format!("Evaluation failed: {error}")),
            },
            DapRequestTag::EvaluateWatch { index, expression } => {
                let target = if self
                    .debug
                    .watches
                    .get(index)
                    .is_some_and(|w| w.expression == expression)
                {
                    Some(index)
                } else {
                    self.debug
                        .watches
                        .iter()
                        .position(|w| w.expression == expression)
                };
                if let Some(idx) = target {
                    match result {
                        Ok(value) => self.debug.set_watch_result(idx, Ok(parse_evaluate(&value))),
                        Err(error) => self.debug.set_watch_result(idx, Err(error)),
                    }
                }
            }
        }
    }

    // ---- rendering: Run and Debug sidebar --------------------------------

    pub(super) fn render_run_debug_body(&mut self, cx: &mut Context<Self>) -> Div {
        let mut body = div().id("debug-scroll").class("sidebar-body debug-sidebar");
        if let Some(error) = self.launch_error.clone() {
            body = body.child(
                div()
                    .class("sidebar-empty")
                    .child(format!("launch.json error: {error}")),
            );
        }

        let status = self.debug.status;
        let active = status.is_active();
        let start_label = if status == DebugStatus::Stopped {
            "Continue"
        } else {
            "Start Debugging"
        };
        let mut controls = div().class("debug-controls");
        let selected_name = self
            .launch_configs
            .get(self.debug.selected_config)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "No Configuration".to_string());
        controls = controls
            .child(
                div()
                    .id("debug-start-button")
                    .class("debug-start-button")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.execute_command("debug.start", window, cx);
                    }))
                    .child(img().src("assets/icons/debug-start.svg"))
                    .child(span().child(start_label)),
            )
            .child(div().class("debug-selected-config").child(selected_name));
        let mut row_actions = div().class("debug-row-actions");
        row_actions = row_actions.child(
            div()
                .id("debug-open-launch-btn")
                .class("debug-link-btn")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.debug_open_launch();
                    cx.notify();
                }))
                .child("Open launch.json"),
        );
        if active {
            row_actions = row_actions.child(
                div()
                    .id("debug-sidebar-stop")
                    .class("debug-link-btn")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.execute_command("debug.stop", window, cx);
                    }))
                    .child("Stop"),
            );
        }
        controls = controls.child(row_actions);
        body = body.child(controls);

        let configs = self.launch_configs.clone();
        if configs.is_empty() {
            body = body.child(
                div()
                    .class("debug-empty")
                    .child("No launch configurations found.")
                    .child(
                        div()
                            .id("debug-create-launch")
                            .class("btn")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.debug_open_launch();
                                cx.notify();
                            }))
                            .child("Create launch.json"),
                    ),
            );
        } else {
            body = body.child(div().class("debug-section-header").child("LAUNCH CONFIGURATIONS"));
            for (i, config) in configs.iter().enumerate() {
                let selected = i == self.debug.selected_config;
                let class = if selected {
                    "debug-config selected"
                } else {
                    "debug-config"
                };
                let play_class = if self.debug.config_name.as_deref() == Some(config.name.as_str())
                    && active
                {
                    "debug-config-play active"
                } else {
                    "debug-config-play"
                };
                body = body.child(
                    div()
                        .id(format!("debug-config-{i}"))
                        .class(class)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.debug.selected_config = i;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .class("debug-config-text")
                                .child(span().class("debug-config-name").child(config.name.clone()))
                                .child(span().class("debug-config-kind").child(config.kind.clone())),
                        )
                        .child(
                            div()
                                .id(format!("debug-config-start-{i}"))
                                .class(play_class)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.debug.selected_config = i;
                                    this.execute_command("debug.start", window, cx);
                                }))
                                .child(img().src("assets/icons/debug-play.svg")),
                        ),
                );
            }
        }

        // Breakpoints list.
        let breakpoints = self.debug.breakpoints.clone();
        body = body.child(
            div()
                .class("debug-section-header")
                .child(format!("BREAKPOINTS ({})", breakpoints.len())),
        );
        if breakpoints.is_empty() {
            body = body.child(
                div()
                    .class("debug-empty-small")
                    .child("Click in the gutter or press F9 to add a breakpoint."),
            );
        } else {
            for (i, bp) in breakpoints.iter().enumerate() {
                let path = bp.path.clone();
                let line = bp.line;
                let label = format!("{}:{}", self.rel_path(&path), line + 1);
                let dot_class = if bp.verified {
                    "debug-bp-dot verified"
                } else {
                    "debug-bp-dot"
                };
                let path_remove = bp.path.clone();
                let menu_path = bp.path.clone();
                let mut badges = String::new();
                if bp.log_message.is_some() {
                    badges.push_str("log");
                }
                if bp.condition.is_some() {
                    if !badges.is_empty() {
                        badges.push(' ');
                    }
                    badges.push_str("cond");
                }
                if bp.hit_condition.is_some() {
                    if !badges.is_empty() {
                        badges.push(' ');
                    }
                    badges.push_str("hit");
                }
                let mut row = div()
                    .id(format!("debug-bp-{i}"))
                    .class("debug-bp-row")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.debug_open_location(&path, line);
                        cx.notify();
                    }))
                    .on_context_menu(cx.listener(move |this, e: &ContextMenuEvent, _, cx| {
                        cx.stop_propagation();
                        this.debug_bp_menu = Some(BreakpointMenuState {
                            path: menu_path.clone(),
                            line,
                            x: e.position.x.0,
                            y: e.position.y.0,
                        });
                        cx.notify();
                    }))
                    .child(div().class(dot_class))
                    .child(span().class("debug-bp-label").child(label));
                if !badges.is_empty() {
                    row = row.child(span().class("debug-bp-badge").child(badges));
                }
                row = row.child(
                    div()
                        .id(format!("debug-bp-remove-{i}"))
                        .class("debug-bp-remove")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.debug_remove_breakpoint(&path_remove, line);
                            cx.notify();
                        }))
                        .child("×"),
                );
                body = body.child(row);
            }
        }

        // Watch expressions.
        let watches = self.debug.watches.clone();
        let stopped = status == DebugStatus::Stopped;
        body = body.child(
            div()
                .class("debug-section-header debug-watch-header")
                .child(span().child("WATCH"))
                .child(
                    div()
                        .id("debug-watch-add")
                        .class("debug-header-btn")
                        .title("Add Expression")
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.debug_add_watch_prompt();
                            cx.notify();
                        }))
                        .child("+"),
                ),
        );
        if watches.is_empty() {
            body = body.child(
                div()
                    .class("debug-empty-small")
                    .child("Add an expression to watch its value while debugging."),
            );
        } else {
            for (i, watch) in watches.iter().enumerate() {
                let value_text = if let Some(error) = &watch.error {
                    error.clone()
                } else if let Some(value) = &watch.value {
                    value.clone()
                } else if stopped {
                    "…".to_string()
                } else {
                    String::new()
                };
                let value_class = if watch.error.is_some() {
                    "debug-watch-value error"
                } else {
                    "debug-watch-value"
                };
                body = body.child(
                    div()
                        .id(format!("debug-watch-{i}"))
                        .class("debug-watch-row")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.debug_evaluate_watches();
                            cx.notify();
                        }))
                        .child(span().class("debug-watch-expr").child(watch.expression.clone()))
                        .child(span().class("debug-watch-sep").child(" = "))
                        .child(span().class(value_class).child(value_text))
                        .child(
                            div()
                                .id(format!("debug-watch-remove-{i}"))
                                .class("debug-bp-remove")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.debug.remove_watch(i);
                                    this.status_message =
                                        Some("Removed watch expression".into());
                                    cx.notify();
                                }))
                                .child("×"),
                        ),
                );
            }
        }

        if active {
            let frames = self.debug.frames.clone();
            body = body.child(div().class("debug-section-header").child("CALL STACK"));
            if frames.is_empty() {
                body = body.child(div().class("debug-empty-small").child(match status {
                    DebugStatus::Stopped => "Loading…",
                    _ => "Running…",
                }));
            } else {
                for (i, frame) in frames.iter().enumerate() {
                    let selected = i == self.debug.selected_frame;
                    let class = if selected {
                        "debug-frame selected"
                    } else {
                        "debug-frame"
                    };
                    let line = frame.line + 1;
                    body = body.child(
                        div()
                            .id(format!("debug-frame-{i}"))
                            .class(class)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.debug_select_frame(i, cx);
                            }))
                            .child(span().class("debug-frame-name").child(frame.name.clone()))
                            .child(span().class("debug-frame-line").child(format!(":{line}"))),
                    );
                }
            }

            let scopes = self.debug.scopes.clone();
            if !scopes.is_empty() {
                body = body.child(div().id("debug-scopes").class("debug-scopes"));
                for (si, scope) in scopes.iter().enumerate() {
                    body = body.child(
                        div()
                            .class("debug-scope-name")
                            .child(scope.name.clone()),
                    );
                    if let Some(vars) = self.debug.variables_by_ref.get(&scope.variables_reference) {
                        for (vi, var) in vars.iter().enumerate() {
                            let value_text = match &var.type_name {
                                Some(t) if !t.is_empty() => format!("{} : {}", var.value, t),
                                _ => var.value.clone(),
                            };
                            body = body.child(
                                div()
                                    .id(format!("debug-var-{si}-{vi}"))
                                    .class("debug-var")
                                    .child(
                                        span()
                                            .class("debug-var-name")
                                            .child(format!("{} = ", var.name)),
                                    )
                                    .child(span().class("debug-var-value").child(value_text)),
                            );
                        }
                    } else if status == DebugStatus::Stopped {
                        body = body
                            .child(div().class("debug-empty-small").child("Loading…"));
                    }
                }
            }
        } else if status == DebugStatus::Inactive {
            body = body.child(
                div()
                    .class("debug-empty-small")
                    .child("Start a debug session with F5."),
            );
        }
        body
    }

    // ---- rendering: debug toolbar -----------------------------------------

    pub(super) fn render_debug_toolbar(&mut self, cx: &mut Context<Self>) -> Div {
        let status = self.debug.status;
        let active = status.is_active();
        let paused = status == DebugStatus::Stopped;
        let running = status == DebugStatus::Running;
        let name = self.debug.config_name.clone().unwrap_or_default();
        let status_text = match status {
            DebugStatus::Starting => format!("{name} · starting"),
            DebugStatus::Running => format!("{name} · running"),
            DebugStatus::Stopped => {
                let suffix = self
                    .debug
                    .current_line
                    .as_ref()
                    .and_then(|(path, line)| {
                        path.file_name()
                            .map(|n| format!("{}:{}", n.to_string_lossy(), line + 1))
                    })
                    .unwrap_or_default();
                if suffix.is_empty() {
                    format!("{name} · paused")
                } else {
                    format!("{name} · paused at {suffix}")
                }
            }
            _ => name,
        };
        let button = |id: &'static str,
                      glyph: &'static str,
                      title: &'static str,
                      enabled: bool,
                      cmd: &'static str,
                      cx: &mut Context<Self>| {
            let mut el = div()
                .id(id)
                .class(if enabled {
                    "debug-tool-btn"
                } else {
                    "debug-tool-btn disabled"
                })
                .title(title)
                .child(glyph);
            if enabled {
                el = el.on_click(cx.listener(move |this, _, window, cx| {
                    this.execute_command(cmd, window, cx);
                }));
            }
            el
        };
        let mut bar = div()
            .id("debug-toolbar")
            .class("debug-toolbar")
            .child(div().class("debug-toolbar-title").child(status_text));
        if paused {
            bar = bar.child(button(
                "debug-toolbar-continue",
                "▶",
                "Continue (F5)",
                true,
                "debug.start",
                cx,
            ));
        } else {
            bar = bar.child(button(
                "debug-toolbar-pause",
                "⏸",
                "Pause (F6)",
                running,
                "debug.pause",
                cx,
            ));
        }
        bar = bar
            .child(button(
                "debug-toolbar-step-over",
                "↷",
                "Step Over (F10)",
                paused,
                "debug.step_over",
                cx,
            ))
            .child(button(
                "debug-toolbar-step-into",
                "↓",
                "Step Into (F11)",
                paused,
                "debug.step_into",
                cx,
            ))
            .child(button(
                "debug-toolbar-step-out",
                "↑",
                "Step Out (Shift+F11)",
                paused,
                "debug.step_out",
                cx,
            ))
            .child(button(
                "debug-toolbar-restart",
                "↻",
                "Restart (Ctrl+Shift+F5)",
                active,
                "debug.restart",
                cx,
            ))
            .child(button(
                "debug-toolbar-stop",
                "■",
                "Stop (Shift+F5)",
                active,
                "debug.stop",
                cx,
            ));
        bar
    }

    // ---- rendering: Debug Console panel ------------------------------------

    pub(super) fn render_debug_console_body(&mut self, cx: &mut Context<Self>) -> Div {
        let focused = self.focus == FocusArea::DebugConsole;
        let mut body = div()
            .id("panel-body")
            .class("panel-body panel-debug-console")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::DebugConsole;
                    cx.stop_propagation();
                    cx.notify();
                }),
            );
        let skip = self.debug.console.len().saturating_sub(400);
        for line in &self.debug.console[skip..] {
            body = body.child(div().class("debug-console-line").child(line.clone()));
        }
        let mut prompt = div()
            .id("debug-console-input")
            .class(if focused {
                "debug-console-prompt focused"
            } else {
                "debug-console-prompt"
            })
            .child(span().class("debug-console-chevron").child("> "));
        if self.debug.console_input.is_empty() {
            prompt = prompt.child(
                span()
                    .class("debug-console-placeholder")
                    .child("Evaluate expression"),
            );
        } else {
            prompt = prompt.child(span().child(self.debug.console_input.clone()));
        }
        if focused {
            prompt = prompt.child(span().class("caret").child(""));
        }
        body = body.child(prompt);
        body
    }

    // ---- rendering: breakpoint context menu --------------------------------

    pub(super) fn render_breakpoint_menu_layer(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let menu = self.debug_bp_menu.clone()?;
        let has_bp = self.debug.breakpoint_at(&menu.path, menu.line);
        let scrim = div().class("menu-scrim").on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.debug_bp_menu = None;
                cx.notify();
            }),
        );
        let item = |id: &'static str, label: &'static str| {
            div().id(id).class("terminal-menu-item").child(label)
        };
        let line = menu.line;
        let (condition_label, hit_label, log_label) = if has_bp {
            (
                "Edit Condition...",
                "Edit Hit Count...",
                "Edit Log Message...",
            )
        } else {
            (
                "Add Conditional Breakpoint...",
                "Add Hit Count Breakpoint...",
                "Add Logpoint...",
            )
        };
        let path_condition = menu.path.clone();
        let path_hit = menu.path.clone();
        let path_log = menu.path.clone();
        let mut dropdown = div()
            .id("breakpoint-menu")
            .class("breakpoint-menu")
            .style(format!("left: {:.1}px; top: {:.1}px;", menu.x, menu.y))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                item("breakpoint-menu-condition", condition_label).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.debug_open_breakpoint_field_prompt(
                            path_condition.clone(),
                            line,
                            BreakpointField::Condition,
                        );
                        cx.notify();
                    },
                )),
            )
            .child(
                item("breakpoint-menu-hit-condition", hit_label).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.debug_open_breakpoint_field_prompt(
                            path_hit.clone(),
                            line,
                            BreakpointField::HitCondition,
                        );
                        cx.notify();
                    },
                )),
            )
            .child(
                item("breakpoint-menu-log-message", log_label).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.debug_open_breakpoint_field_prompt(
                            path_log.clone(),
                            line,
                            BreakpointField::LogMessage,
                        );
                        cx.notify();
                    },
                )),
            );
        if has_bp {
            let path_remove = menu.path.clone();
            dropdown = dropdown.child(
                item("breakpoint-menu-remove", "Remove Breakpoint").on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.debug_bp_menu = None;
                        this.debug_remove_breakpoint(&path_remove, line);
                        cx.notify();
                    },
                )),
            );
        }
        Some(div().child(scrim).child(dropdown))
    }

    pub(super) fn debug_status_text(&self) -> Option<String> {
        if !self.debug.is_active() {
            return None;
        }
        let name = self.debug.config_name.clone().unwrap_or_default();
        let icon = match self.debug.status {
            DebugStatus::Starting => "◐",
            DebugStatus::Running => "▶",
            DebugStatus::Stopped => "⏸",
            _ => "▶",
        };
        match (self.debug.status, &self.debug.current_line) {
            (DebugStatus::Stopped, Some((path, line))) => {
                let fname = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                Some(format!("{icon} {name} {fname}:{}", line + 1))
            }
            _ => Some(format!("{icon} {name}")),
        }
    }

    pub(super) fn debug_open_sidebar(&mut self) {
        self.sidebar = SidebarView::RunDebug;
        self.sidebar_visible = true;
        self.focus = FocusArea::Explorer;
    }

    pub(super) fn debug_open_console(&mut self) {
        self.panel_visible = true;
        self.panel_tab = PanelTab::DebugConsole;
        self.focus = FocusArea::DebugConsole;
    }
}
