//! Bottom panel: Problems (LSP diagnostics), Output (LSP/extension logs) and
//! the integrated Terminal (PTY-backed, rendered from `TerminalModel`).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use blenderui::prelude::*;

use crate::model::document::{Position, char_col_from_utf16};
use crate::model::settings::TerminalProfile;
use crate::model::task::{ProblemApplyTo, TaskProblem, TaskProblemMatcherSet};
use crate::model::terminal::{Cell, TermColor, TerminalModel, TerminalMouseEvent};
use crate::services::lsp::{Diagnostic, LspPosition, LspRange};
use crate::services::pty::{TerminalCallback, TerminalEvent, TerminalSession, TerminalSpec};

use super::icons;
use super::{
    DEFAULT_OUTPUT_CHANNEL, ExtTerminal, FONT_SIZE, FocusArea, InputPurpose, PanelTab,
    TaskTerminal, TERM_FONT, TERM_LINE_H, TerminalView, Workbench,
};

const PANEL_HEADER_H: f32 = 30.0;
const TERMINAL_SEARCH_LIMIT: usize = 20_000;

struct PreparedTask {
    execution_id: String,
    label: String,
    is_background: bool,
    is_custom: bool,
    problem_matcher: Option<TaskProblemMatcherSet>,
    spec: Option<TerminalSpec>,
}

fn ansi256_rgb(i: u8) -> (u8, u8, u8) {
    match i {
        16..=231 => {
            let i = i - 16;
            let r = i / 36;
            let g = (i % 36) / 6;
            let b = i % 6;
            let conv = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (conv(r), conv(g), conv(b))
        }
        232..=255 => {
            let v = 8 + (i - 232) * 10;
            (v, v, v)
        }
        _ => (0, 0, 0),
    }
}

pub(super) fn shell_quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:@%+=,".contains(c))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// Build the shell spec for `window.createTerminal`. An extension-supplied
/// `shellPath` is a literal executable path (not a command line); when absent
/// fall back to the user's configured terminal shell.
fn extension_terminal_spec(
    shell_path: Option<&str>,
    shell_args: Vec<String>,
    configured_shell: Option<&str>,
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
    rows: u16,
    cols: u16,
) -> TerminalSpec {
    let mut spec = match shell_path.map(str::trim).filter(|path| !path.is_empty()) {
        Some(path) => TerminalSpec {
            command: vec![path.to_string()],
            cwd,
            env: Vec::new(),
            env_remove: Vec::new(),
            rows,
            cols,
        },
        None => TerminalSpec::shell(configured_shell, cwd, rows, cols),
    };
    spec.command.extend(shell_args);
    spec.env = env;
    spec
}

/// Run an external-terminal command detached from the integrated PTY/UI.
/// Returns the spawned process id; a waiter thread reaps the child.
fn spawn_external_terminal(spec: &TerminalSpec) -> Result<u32, String> {
    use std::process::{Command, Stdio};
    if spec.command.is_empty() {
        return Err("empty external terminal command".into());
    }
    let mut cmd = Command::new(&spec.command[0]);
    if spec.command.len() > 1 {
        cmd.args(&spec.command[1..]);
    }
    if let Some(cwd) = &spec.cwd {
        if cwd.is_dir() {
            cmd.current_dir(cwd);
        }
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    for key in &spec.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", spec.command[0]))?;
    let pid = child.id();
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

fn term_rgb(r: u8, g: u8, b: u8) -> Rgba {
    rgb(((r as u32) << 16) | ((g as u32) << 8) | b as u32)
}

impl Workbench {
    // ---- terminal lifecycle -------------------------------------------------

    pub(super) fn ensure_terminal(&mut self, cx: &mut Context<Self>) {
        if self.terminal.as_ref().is_some_and(|t| {
            t.exited.is_none()
                && (t.session.is_some() || t.ext_pty_id.is_some() || self.task_is_custom)
        }) {
            return;
        }
        let profile = self.settings.default_terminal_profile().cloned();
        let profile_name = profile.as_ref().map(|p| p.name.clone());
        let rows = self.terminal_rows_hint();
        let cols = self.terminal_cols_hint();
        let spec = self.spec_for_terminal_profile(
            profile.as_ref(),
            self.workspace.root.clone(),
            rows,
            cols,
        );
        self.start_terminal_spec(spec, cx);
        self.terminal_profile_name = profile_name;
    }

    /// Build a terminal spec from a configured profile (or the default shell
    /// when `profile` is `None`), substituting `${workspaceFolder}` in cwd.
    fn spec_for_terminal_profile(
        &self,
        profile: Option<&TerminalProfile>,
        cwd: Option<PathBuf>,
        rows: u16,
        cols: u16,
    ) -> TerminalSpec {
        let shell = profile
            .and_then(|p| p.path.as_deref())
            .or(self.settings.terminal_shell.as_deref());
        let mut spec = TerminalSpec::shell(shell, cwd.clone(), rows, cols);
        let Some(profile) = profile else {
            return spec;
        };
        spec.command.extend(profile.args.iter().cloned());
        for (key, value) in &profile.env {
            spec.env.push((key.clone(), value.clone()));
        }
        if let Some(raw_cwd) = &profile.cwd {
            let root = self.workspace.root.as_deref();
            let substituted = match root {
                Some(root) => raw_cwd.replace("${workspaceFolder}", &root.to_string_lossy()),
                None => raw_cwd.clone(),
            };
            let expanded = super::expand_home(&substituted);
            spec.cwd = Some(if expanded.is_absolute() {
                expanded
            } else if let Some(root) = root {
                root.join(expanded)
            } else {
                expanded
            });
        }
        spec
    }

    /// Start a new primary terminal using a named profile, or the fallback
    /// shell when `name` is `None`.
    pub(super) fn start_terminal_with_profile(
        &mut self,
        name: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let profile = name
            .and_then(|name| self.settings.terminal_profile(name))
            .cloned();
        let profile_name = profile.as_ref().map(|p| p.name.clone());
        let rows = self.terminal_rows_hint();
        let cols = self.terminal_cols_hint();
        let spec = self.spec_for_terminal_profile(
            profile.as_ref(),
            self.workspace.root.clone(),
            rows,
            cols,
        );
        self.panel_visible = true;
        self.panel_tab = PanelTab::Terminal;
        self.focus = FocusArea::Terminal;
        self.start_terminal_spec(spec, cx);
        self.terminal_profile_name = profile_name;
        if let Some(name) = self.terminal_profile_name.as_deref() {
            self.status_message = Some(format!("Started terminal profile: {name}"));
        }
        cx.notify();
    }

    /// Persist the default terminal profile selection (or clear it for the
    /// built-in default shell).
    pub(super) fn set_default_terminal_profile(
        &mut self,
        name: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let key = crate::model::settings::terminal_default_profile_setting_key();
        let saved = match name {
            Some(name) => {
                self.persist_user_setting(key, serde_json::Value::String(name.to_string()))
            }
            None => self.persist_remove_user_setting(key),
        };
        if saved {
            self.settings.terminal_default_profile = name.map(str::to_string);
            self.status_message = Some(match name {
                Some(name) => format!("Default terminal profile: {name}"),
                None => "Default terminal profile: Default Shell".to_string(),
            });
        }
        cx.notify();
    }

    pub(super) fn restart_terminal(&mut self, cx: &mut Context<Self>) {
        self.teardown_primary_terminal(cx);
        self.ensure_terminal(cx);
    }

    /// Start a terminal running an explicit command (used by tests and tools).
    pub fn start_terminal_command(
        &mut self,
        command: Vec<String>,
        cwd: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let spec = TerminalSpec {
            command,
            cwd: cwd.or_else(|| self.workspace.root.clone()),
            env: Vec::new(),
            env_remove: Vec::new(),
            rows: self.terminal_rows_hint(),
            cols: self.terminal_cols_hint(),
        };
        self.panel_visible = true;
        self.panel_tab = PanelTab::Terminal;
        self.focus = FocusArea::Terminal;
        self.start_terminal_spec(spec, cx);
    }

    /// Handle an adapter-initiated DAP `runInTerminal` request by spawning the
    /// requested command in bucode's integrated PTY terminal.
    pub(super) fn debug_run_in_terminal(
        &mut self,
        args: &serde_json::Value,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, String> {
        let argv: Vec<String> = args
            .get("args")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| "runInTerminal requires an args array".to_string())?
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| value.to_string())
            })
            .collect();
        if argv.is_empty() {
            return Err("runInTerminal requires a non-empty args array".into());
        }
        let root = self.workspace.root.clone();
        let cwd = args
            .get("cwd")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(|cwd| {
                let path = PathBuf::from(cwd);
                if path.is_absolute() {
                    path
                } else if let Some(root) = &root {
                    root.join(path)
                } else {
                    path
                }
            })
            .or(root);
        let kind = args
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|kind| !kind.is_empty())
            .unwrap_or("integrated");
        if kind != "integrated" && kind != "external" {
            return Err(format!("runInTerminal kind '{kind}' is not supported"));
        }
        let mut env: Vec<(String, String)> = Vec::new();
        let mut env_remove: Vec<String> = Vec::new();
        if let Some(map) = args.get("env").and_then(serde_json::Value::as_object) {
            for (key, value) in map {
                match value {
                    serde_json::Value::String(text) => {
                        env.push((key.clone(), text.clone()));
                    }
                    serde_json::Value::Null => env_remove.push(key.clone()),
                    _ => {}
                }
            }
        }
        let rows = self.terminal_rows_hint();
        let cols = self.terminal_cols_hint();
        let args_can_shell = args
            .get("argsCanBeInterpretedByShell")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let spec = if args_can_shell {
            let mut spec = TerminalSpec::shell(
                self.settings.terminal_shell.as_deref(),
                cwd,
                rows,
                cols,
            );
            spec.env = env;
            spec.env_remove = env_remove;
            spec.command.push("-c".into());
            spec.command.push(
                argv.iter()
                    .map(|arg| shell_quote_arg(arg))
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            spec
        } else {
            TerminalSpec {
                command: argv,
                cwd,
                env,
                env_remove,
                rows,
                cols,
            }
        };
        if kind == "external" {
            let pid = spawn_external_terminal(&spec)?;
            return Ok(serde_json::json!({
                "processId": pid,
                "shellProcessId": pid,
            }));
        }
        let title = args
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_string);
        self.panel_visible = true;
        self.panel_tab = PanelTab::Terminal;
        self.start_terminal_spec(spec, cx);
        let pid = self
            .terminal
            .as_ref()
            .and_then(|view| view.session.as_ref())
            .and_then(|session| session.pid());
        if pid.is_some() {
            self.ext_terminal_id = None;
            self.ext_terminal_name = title;
        }
        match pid {
            Some(pid) => Ok(serde_json::json!({
                "processId": pid,
                "shellProcessId": pid,
            })),
            None => Err(self
                .status_message
                .clone()
                .unwrap_or_else(|| "failed to start terminal".to_string())),
        }
    }

    fn terminal_rows_hint(&self) -> u16 {
        (((self.panel_h - PANEL_HEADER_H - 12.0) / TERM_LINE_H).floor() as i64).clamp(4, 200) as u16
    }

    fn terminal_cols_hint(&self) -> u16 {
        let term_char_w = (self.char_w * TERM_FONT / FONT_SIZE).max(4.0);
        (((self.geom.vp_w - 18.0) / term_char_w).floor() as i64).clamp(20, 500) as u16
    }

    /// Kill/close whatever currently occupies the primary terminal slot and
    /// clear all task/extension metadata tied to it. Callers that are about to
    /// create a new terminal must set their metadata *after* this runs.
    fn teardown_primary_terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.task_execution_id.clone() {
            self.on_task_terminate(&id, cx);
        }
        self.task_execution_id = None;
        self.task_label = None;
        self.task_is_background = false;
        self.task_is_custom = false;
        self.task_problem_matcher = None;
        self.ext_terminal_id = None;
        self.ext_terminal_name = None;
        self.terminal_profile_name = None;
        self.reset_terminal_search_cache();
        if let Some(view) = self.terminal.take() {
            if let Some(session) = view.session {
                session.kill();
            }
            if let Some(pty_id) = view.ext_pty_id {
                if let Some(host) = &self.exthost {
                    host.terminal_pty_close(pty_id);
                }
            }
        }
    }

    fn start_terminal_spec(&mut self, spec: TerminalSpec, cx: &mut Context<Self>) {
        self.teardown_primary_terminal(cx);
        self.terminal_generation += 1;
        let generation = self.terminal_generation;
        let rows = spec.rows.max(1) as usize;
        let cols = spec.cols.max(1) as usize;
        let model = TerminalModel::new(rows, cols);
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let callback: TerminalCallback = Arc::new(move |event| {
            let sender = sender.clone();
            sender.send(move |app| {
                weak.update(app, |wb, cx| {
                    wb.on_terminal_event(generation, event, cx);
                    cx.notify();
                });
            });
        });
        match TerminalSession::spawn(&spec, callback) {
            Ok(session) => {
                self.terminal = Some(TerminalView {
                    model,
                    session: Some(session),
                    ext_pty_id: None,
                    rows,
                    cols,
                    generation,
                    exited: None,
                    scroll_back: 0,
                    selection_anchor: None,
                    selection_head: None,
                    selecting: false,
                    menu_pos: None,
                    focus_reported: false,
                });
            }
            Err(e) => {
                self.status_message = Some(format!("Terminal failed: {e}"));
                self.terminal = Some(TerminalView {
                    model,
                    session: None,
                    ext_pty_id: None,
                    rows,
                    cols,
                    generation,
                    exited: Some(-1),
                    scroll_back: 0,
                    selection_anchor: None,
                    selection_head: None,
                    selecting: false,
                    menu_pos: None,
                    focus_reported: false,
                });
            }
        }
    }

    /// Create a terminal for an extension-provided pseudoterminal
    /// (`window.createTerminal({ pty })`). Output arrives via
    /// `TerminalPtyWrite`; input and resize are forwarded to the shim.
    pub(super) fn ext_terminal_create_pty(
        &mut self,
        id: String,
        name: String,
        pty_id: i64,
        cx: &mut Context<Self>,
    ) {
        self.terminal_generation += 1;
        let generation = self.terminal_generation;
        let rows = self.terminal_rows_hint().max(1) as usize;
        let cols = self.terminal_cols_hint().max(1) as usize;
        let model = TerminalModel::new(rows, cols);
        let view = TerminalView {
            model,
            session: None,
            ext_pty_id: Some(pty_id),
            rows,
            cols,
            generation,
            exited: None,
            scroll_back: 0,
            selection_anchor: None,
            selection_head: None,
            selecting: false,
            menu_pos: None,
            focus_reported: false,
        };
        if self.ext_terminal_id.is_some() || self.task_execution_id.is_some() {
            self.ext_terminals.push(ExtTerminal { id, name, view });
        } else {
            // Replacing a plain terminal must not leak its child session.
            self.teardown_primary_terminal(cx);
            self.terminal = Some(view);
            self.ext_terminal_id = Some(id);
            self.ext_terminal_name = Some(name);
        }
        if let Some(host) = &self.exthost {
            host.terminal_pty_open(pty_id, rows as u16, cols as u16);
        }
        cx.notify();
    }

    pub(super) fn ext_terminal_create(
        &mut self,
        id: String,
        name: String,
        shell_path: Option<String>,
        shell_args: Vec<String>,
        cwd: Option<PathBuf>,
        env: std::collections::HashMap<String, String>,
        cx: &mut Context<Self>,
    ) {
        let cwd = cwd.or_else(|| self.workspace.root.clone());
        let spec = extension_terminal_spec(
            shell_path.as_deref(),
            shell_args,
            self.settings.terminal_shell.as_deref(),
            cwd,
            env.into_iter().collect(),
            self.terminal_rows_hint(),
            self.terminal_cols_hint(),
        );
        if self.ext_terminal_id.is_some() || self.task_execution_id.is_some() {
            self.terminal_generation += 1;
            let generation = self.terminal_generation;
            let rows = spec.rows.max(1) as usize;
            let cols = spec.cols.max(1) as usize;
            let model = TerminalModel::new(rows, cols);
            let sender = cx.ui_sender();
            let weak = cx.weak_entity();
            let callback: TerminalCallback = Arc::new(move |event| {
                let sender = sender.clone();
                sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        wb.on_terminal_event(generation, event, cx);
                        cx.notify();
                    });
                });
            });
            let (session, exited) = match TerminalSession::spawn(&spec, callback) {
                Ok(session) => (Some(session), None),
                Err(error) => {
                    self.status_message = Some(format!("Terminal failed: {error}"));
                    (None, Some(-1))
                }
            };
            self.ext_terminals.push(ExtTerminal {
                id,
                name,
                view: TerminalView {
                    model,
                    session,
                    ext_pty_id: None,
                    rows,
                    cols,
                    generation,
                    exited,
                    scroll_back: 0,
                    selection_anchor: None,
                    selection_head: None,
                    selecting: false,
                    menu_pos: None,
                    focus_reported: false,
                },
            });
            cx.notify();
            return;
        }
        self.start_terminal_spec(spec, cx);
        self.ext_terminal_id = Some(id);
        self.ext_terminal_name = Some(name);
        cx.notify();
    }

    pub(super) fn ext_terminal_send_text(
        &mut self,
        id: &str,
        text: &str,
        add_new_line: bool,
        cx: &mut Context<Self>,
    ) {
        let mut bytes = text.as_bytes().to_vec();
        if add_new_line {
            bytes.push(b'\r');
        }
        if self.ext_terminal_id.as_deref() == Some(id) {
            let pty_id = if let Some(view) = self.terminal.as_mut() {
                if let Some(session) = &view.session {
                    session.write(&bytes);
                    view.scroll_back = 0;
                    None
                } else {
                    view.ext_pty_id
                }
            } else {
                None
            };
            if let (Some(pty_id), Some(host)) = (pty_id, &self.exthost) {
                host.terminal_pty_input(pty_id, String::from_utf8_lossy(&bytes).into_owned());
            }
        } else if let Some(terminal) = self
            .ext_terminals
            .iter_mut()
            .find(|terminal| terminal.id == id)
        {
            let pty_id = if let Some(session) = &terminal.view.session {
                session.write(&bytes);
                terminal.view.scroll_back = 0;
                None
            } else {
                terminal.view.ext_pty_id
            };
            if let (Some(pty_id), Some(host)) = (pty_id, &self.exthost) {
                host.terminal_pty_input(pty_id, String::from_utf8_lossy(&bytes).into_owned());
            }
        }
        cx.notify();
    }

    /// Maximize or restore the bottom panel height (VS Code's
    /// `workbench.action.toggleMaximizedPanel`). A hidden panel is revealed
    /// before maximizing, matching the upstream action.
    pub(crate) fn toggle_maximized_panel(&mut self) {
        if self.panel_maximized {
            self.restore_panel_size();
        } else {
            self.panel_visible = true;
            let max = (self.geom.win_h - 180.0).max(100.0);
            self.panel_h_restore = self.panel_h.clamp(100.0, max);
            self.panel_maximized = true;
            self.panel_h = (self.geom.win_h - 140.0).max(220.0);
        }
        self.schedule_session_save();
    }

    pub(crate) fn restore_panel_size(&mut self) {
        if self.panel_maximized {
            self.panel_maximized = false;
            let max = (self.geom.win_h - 180.0).max(100.0);
            self.panel_h = self.panel_h_restore.clamp(100.0, max);
        }
    }

    /// Hide the bottom panel, restoring its docked height when it was maximized.
    pub(crate) fn hide_panel(&mut self) {
        self.restore_panel_size();
        self.panel_visible = false;
        self.chat_participant_menu_open = false;
        self.chat_mode_menu_open = false;
        self.chat_model_menu_open = false;
    }

    pub(super) fn ext_terminal_show(
        &mut self,
        id: &str,
        preserve_focus: bool,
        cx: &mut Context<Self>,
    ) {
        if self.ext_terminal_id.as_deref() != Some(id) {
            if !self.ext_terminals.iter().any(|terminal| terminal.id == id) {
                return;
            }
            self.select_ext_terminal(id, preserve_focus);
            cx.notify();
            return;
        }
        self.panel_visible = true;
        self.panel_tab = PanelTab::Terminal;
        if !preserve_focus {
            self.focus = FocusArea::Terminal;
        }
        cx.notify();
    }

    pub(super) fn ext_terminal_hide(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.ext_terminal_id.as_deref() != Some(id) {
            return;
        }
        self.hide_panel();
        if self.focus == FocusArea::Terminal {
            self.focus = FocusArea::Editor;
        }
        cx.notify();
    }

    pub(super) fn ext_terminal_dispose(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.ext_terminal_id.as_deref() == Some(id) {
            if let Some(view) = self.terminal.take() {
                if let Some(session) = view.session {
                    session.kill();
                }
                if let Some(pty_id) = view.ext_pty_id {
                    if let Some(host) = &self.exthost {
                        host.terminal_pty_close(pty_id);
                    }
                }
            }
            self.ext_terminal_id = None;
            self.ext_terminal_name = None;
            self.terminal_profile_name = None;
            if !self.ext_terminals.is_empty() {
                let next = self.ext_terminals.remove(0);
                self.terminal = Some(next.view);
                self.ext_terminal_id = Some(next.id);
                self.ext_terminal_name = Some(next.name);
                self.task_execution_id = None;
                self.task_label = None;
                self.task_is_background = false;
                self.task_is_custom = false;
                self.task_problem_matcher = None;
                self.panel_visible = true;
                self.panel_tab = PanelTab::Terminal;
            } else {
                if self.panel_tab == PanelTab::Terminal {
                    self.hide_panel();
                }
                if self.focus == FocusArea::Terminal {
                    self.focus = FocusArea::Editor;
                }
            }
        } else if let Some(index) = self
            .ext_terminals
            .iter()
            .position(|terminal| terminal.id == id)
        {
            let terminal = self.ext_terminals.remove(index);
            if let Some(session) = terminal.view.session {
                session.kill();
            }
            if let Some(pty_id) = terminal.view.ext_pty_id {
                if let Some(host) = &self.exthost {
                    host.terminal_pty_close(pty_id);
                }
            }
        }
        cx.notify();
    }

    fn select_ext_terminal(&mut self, id: &str, preserve_focus: bool) {
        let Some(index) = self
            .ext_terminals
            .iter()
            .position(|terminal| terminal.id == id)
        else {
            return;
        };
        let next = self.ext_terminals.remove(index);
        let old_view = self.terminal.take();
        let old_ext_id = self.ext_terminal_id.take();
        let old_ext_name = self.ext_terminal_name.take();
        let old_task_id = self.task_execution_id.take();
        let old_task_label = self.task_label.take();
        let old_background = self.task_is_background;
        let old_custom = self.task_is_custom;
        let old_matcher = self.task_problem_matcher.take();
        self.terminal = Some(next.view);
        self.ext_terminal_id = Some(next.id);
        self.ext_terminal_name = Some(next.name);
        self.terminal_profile_name = None;
        self.task_execution_id = None;
        self.task_label = None;
        self.task_is_background = false;
        self.task_is_custom = false;
        self.task_problem_matcher = None;
        if let Some(view) = old_view {
            if let Some(old_id) = old_ext_id {
                self.ext_terminals.push(ExtTerminal {
                    id: old_id,
                    name: old_ext_name.unwrap_or_else(|| "Terminal".to_string()),
                    view,
                });
            } else if old_task_id.is_some() {
                self.task_terminals.push(TaskTerminal {
                    execution_id: old_task_id.unwrap_or_default(),
                    label: old_task_label.unwrap_or_else(|| "Task".to_string()),
                    is_background: old_background,
                    is_custom: old_custom,
                    closed: view.exited.is_some(),
                    problem_matcher: old_matcher,
                    view,
                });
            }
        }
        self.panel_visible = true;
        self.panel_tab = PanelTab::Terminal;
        if !preserve_focus {
            self.focus = FocusArea::Terminal;
        }
    }

    fn prepare_task(
        &self,
        execution_id: String,
        task: crate::services::exthost::ExtTaskExecution,
        rows: u16,
        cols: u16,
    ) -> Result<PreparedTask, String> {
        let label = if task.name.trim().is_empty() {
            "Task".to_string()
        } else {
            task.name.clone()
        };
        let cwd = task
            .cwd
            .clone()
            .map(|path| {
                if path.is_absolute() {
                    path
                } else if let Some(root) = &self.workspace.root {
                    root.join(path)
                } else {
                    path
                }
            })
            .or_else(|| self.workspace.root.clone());
        let problem_matcher = TaskProblemMatcherSet::new(
            &task.problem_matcher_defs,
            cwd.as_deref(),
            self.workspace.root.as_deref(),
        );
        let problem_matcher = (!problem_matcher.is_empty()).then_some(problem_matcher);
        let is_background = task.is_background;
        if task.kind == "custom" {
            return Ok(PreparedTask {
                execution_id,
                label,
                is_background,
                is_custom: true,
                problem_matcher,
                spec: None,
            });
        }
        let spec = match task.kind.as_str() {
            "process" => {
                let program = task
                    .process
                    .or(task.command)
                    .filter(|p| !p.trim().is_empty())
                    .ok_or_else(|| "process task has no executable".to_string())?;
                let mut command = vec![program];
                command.extend(task.args);
                TerminalSpec {
                    command,
                    cwd,
                    env: task.env.into_iter().collect(),
                    env_remove: Vec::new(),
                    rows,
                    cols,
                }
            }
            "shell" => {
                let shell = task
                    .shell_path
                    .or_else(|| self.settings.terminal_shell.clone());
                let mut spec = TerminalSpec::shell(shell.as_deref(), cwd, rows, cols);
                spec.command.extend(task.shell_args);
                let line = if let Some(line) = task
                    .command_line
                    .filter(|line| !line.trim().is_empty())
                {
                    line
                } else if let Some(command) = task.command.filter(|cmd| !cmd.trim().is_empty()) {
                    let mut line = shell_quote_arg(&command);
                    for arg in &task.args {
                        line.push(' ');
                        line.push_str(&shell_quote_arg(arg));
                    }
                    line
                } else {
                    return Err("shell task has no command".to_string());
                };
                spec.command.push(if cfg!(windows) { "/C" } else { "-c" }.to_string());
                spec.command.push(line);
                spec.env = task.env.into_iter().collect();
                spec
            }
            other => return Err(format!("unsupported task execution kind: {other}")),
        };
        Ok(PreparedTask {
            execution_id,
            label,
            is_background,
            is_custom: false,
            problem_matcher,
            spec: Some(spec),
        })
    }

    pub(super) fn start_extension_task(
        &mut self,
        execution_id: String,
        task: crate::services::exthost::ExtTaskExecution,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let rows = self.terminal_rows_hint();
        let cols = self.terminal_cols_hint();
        let prepared = self.prepare_task(execution_id, task, rows, cols)?;
        if self.task_execution_id.is_some() {
            return self.start_extra_task(prepared, cx);
        }
        self.start_primary_task(prepared, cx)
    }

    fn start_primary_task(
        &mut self,
        prepared: PreparedTask,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if prepared.is_custom {
            self.start_custom_task_terminal(cx);
            self.task_diagnostics.clear();
            self.diagnostic_counts_cache.set(None);
            self.task_is_background = prepared.is_background;
            self.task_is_custom = prepared.is_custom;
            self.task_problem_matcher = prepared.problem_matcher;
            self.task_execution_id = Some(prepared.execution_id);
            self.task_label = Some(prepared.label.clone());
            self.panel_visible = true;
            self.panel_tab = PanelTab::Terminal;
            self.focus = FocusArea::Terminal;
            return Ok(());
        }
        let Some(spec) = prepared.spec else {
            return Err("task has no execution".to_string());
        };
        self.start_terminal_spec(spec, cx);
        let started = self
            .terminal
            .as_ref()
            .is_some_and(|view| view.session.is_some() && view.exited.is_none());
        if !started {
            return Err("failed to start task process".to_string());
        }
        self.task_diagnostics.clear();
        self.diagnostic_counts_cache.set(None);
        self.task_is_background = prepared.is_background;
        self.task_is_custom = prepared.is_custom;
        self.task_problem_matcher = prepared.problem_matcher;
        self.task_execution_id = Some(prepared.execution_id);
        self.task_label = Some(prepared.label.clone());
        self.panel_visible = true;
        self.panel_tab = PanelTab::Terminal;
        self.focus = FocusArea::Terminal;
        Ok(())
    }

    fn start_extra_task(
        &mut self,
        prepared: PreparedTask,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.terminal_generation += 1;
        let generation = self.terminal_generation;
        let rows = self
            .terminal
            .as_ref()
            .map(|view| view.rows)
            .unwrap_or_else(|| self.terminal_rows_hint().max(1) as usize);
        let cols = self
            .terminal
            .as_ref()
            .map(|view| view.cols)
            .unwrap_or_else(|| self.terminal_cols_hint().max(1) as usize);
        let model = TerminalModel::new(rows, cols);
        let session = if prepared.is_custom {
            None
        } else {
            let Some(spec) = prepared.spec else {
                return Err("task has no execution".to_string());
            };
            let sender = cx.ui_sender();
            let weak = cx.weak_entity();
            let callback: TerminalCallback = Arc::new(move |event| {
                let sender = sender.clone();
                sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        wb.on_terminal_event(generation, event, cx);
                        cx.notify();
                    });
                });
            });
            Some(
                TerminalSession::spawn(&spec, callback)
                    .map_err(|error| format!("failed to start task process: {error}"))?,
            )
        };
        self.task_terminals.push(TaskTerminal {
            execution_id: prepared.execution_id,
            label: prepared.label,
            is_background: prepared.is_background,
            is_custom: prepared.is_custom,
            closed: false,
            problem_matcher: prepared.problem_matcher,
            view: TerminalView {
                model,
                session,
                ext_pty_id: None,
                rows,
                cols,
                generation,
                exited: None,
                scroll_back: 0,
                selection_anchor: None,
                selection_head: None,
                selecting: false,
                menu_pos: None,
                focus_reported: false,
            },
        });
        if self.task_terminals.len() > 8 {
            // Prefer evicting an exited terminal, but always enforce the hard
            // cap even when every background task is still running so PTYs and
            // reader threads cannot grow without bound. Run the same lifecycle
            // cleanup as a natural exit so matchers, the extension host, and
            // debug prelaunch waiters do not leak state.
            let index = self
                .task_terminals
                .iter()
                .position(|terminal| terminal.closed)
                .unwrap_or(0);
            let mut removed = self.task_terminals.remove(index);
            let was_closed = removed.closed;
            if let Some(session) = removed.view.session.take() {
                session.kill();
            }
            let problems = removed
                .problem_matcher
                .as_mut()
                .map(|matcher| matcher.finish())
                .unwrap_or_default();
            removed.problem_matcher = None;
            self.apply_task_problems(problems);
            if !was_closed {
                let execution_id = removed.execution_id.clone();
                if let Some(host) = &self.exthost {
                    host.notify_task_ended(&execution_id, None);
                }
                self.debug_prelaunch_task_exited(&execution_id, None, cx);
            }
        }
        self.panel_visible = true;
        self.panel_tab = PanelTab::Terminal;
        self.focus = FocusArea::Terminal;
        Ok(())
    }

    fn start_custom_task_terminal(&mut self, cx: &mut Context<Self>) {
        self.teardown_primary_terminal(cx);
        self.terminal_generation += 1;
        let generation = self.terminal_generation;
        let rows = self.terminal_rows_hint().max(1) as usize;
        let cols = self.terminal_cols_hint().max(1) as usize;
        let model = TerminalModel::new(rows, cols);
        self.terminal = Some(TerminalView {
            model,
            session: None,
            ext_pty_id: None,
            rows,
            cols,
            generation,
            exited: None,
            scroll_back: 0,
            selection_anchor: None,
            selection_head: None,
            selecting: false,
            menu_pos: None,
            focus_reported: false,
        });
    }

    fn feed_terminal_bytes(&mut self, bytes: &[u8]) {
        let replies = {
            let Some(view) = self.terminal.as_mut() else {
                return;
            };
            view.model.feed(bytes);
            let replies = view.model.take_responses();
            let max = view.model.scrollback_len();
            view.scroll_back = view.scroll_back.min(max);
            replies
        };
        if !replies.is_empty() {
            let mut sent = false;
            if let Some(view) = self.terminal.as_ref() {
                if let Some(session) = &view.session {
                    session.write(&replies);
                    sent = true;
                }
            }
            if !sent && self.task_is_custom {
                if let Some(id) = self.task_execution_id.clone() {
                    if let Some(host) = &self.exthost {
                        host.notify_task_input(&id, &String::from_utf8_lossy(&replies));
                    }
                }
            }
        }
        let problems = if self.task_execution_id.is_some() {
            self.task_problem_matcher
                .as_mut()
                .map(|matcher| matcher.feed_bytes(bytes))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        self.apply_task_problems(problems);
    }

    fn apply_task_problems(&mut self, problems: Vec<TaskProblem>) {
        if problems.is_empty() {
            return;
        }
        let needs_open_state = problems
            .iter()
            .any(|problem| problem.apply_to != ProblemApplyTo::AllDocuments);
        let open_docs: HashSet<PathBuf> = if needs_open_state {
            self.docs
                .iter()
                .filter_map(|open| open.doc.path.as_deref())
                .map(Self::diag_key)
                .collect()
        } else {
            HashSet::new()
        };
        for problem in problems {
            let key = Self::diag_key(&problem.path);
            let is_open = if needs_open_state {
                open_docs.contains(&key)
            } else {
                false
            };
            match problem.apply_to {
                ProblemApplyTo::OpenDocuments if !is_open => continue,
                ProblemApplyTo::ClosedDocuments if is_open => continue,
                _ => {}
            }
            let end_line = problem.end_line.unwrap_or(problem.line);
            let end_column = problem
                .end_column
                .unwrap_or(problem.column.saturating_add(1));
            let diag = Diagnostic {
                range: LspRange {
                    start: LspPosition {
                        line: problem.line.min(u32::MAX as usize) as u32,
                        character: problem.column.min(u32::MAX as usize) as u32,
                    },
                    end: LspPosition {
                        line: end_line.min(u32::MAX as usize) as u32,
                        character: end_column.min(u32::MAX as usize) as u32,
                    },
                },
                severity: Some(problem.severity.clamp(1, 4)),
                code: problem.code.map(serde_json::Value::String),
                source: Some(problem.source),
                message: problem.message,
                tags: None,
            };
            self.task_diagnostics.entry(key).or_default().push(diag);
            self.diagnostic_counts_cache.set(None);
        }
    }

    fn finish_task_problem_output(&mut self) {
        let problems = self
            .task_problem_matcher
            .as_mut()
            .map(|matcher| matcher.finish())
            .unwrap_or_default();
        self.apply_task_problems(problems);
        self.task_problem_matcher = None;
    }

    pub(super) fn on_custom_task_output(&mut self, execution_id: &str, text: &str) {
        if self.task_execution_id.as_deref() == Some(execution_id) {
            self.feed_terminal_bytes(text.as_bytes());
            return;
        }
        let Some(index) = self
            .task_terminals
            .iter()
            .position(|terminal| terminal.execution_id == execution_id)
        else {
            return;
        };
        let (problems, replies) = {
            let terminal = &mut self.task_terminals[index];
            if terminal.closed {
                return;
            }
            terminal.view.model.feed(text.as_bytes());
            let replies = terminal.view.model.take_responses();
            let max = terminal.view.model.scrollback_len();
            terminal.view.scroll_back = terminal.view.scroll_back.min(max);
            let problems = terminal
                .problem_matcher
                .as_mut()
                .map(|matcher| matcher.feed_bytes(text.as_bytes()))
                .unwrap_or_default();
            (problems, replies)
        };
        if !replies.is_empty() {
            if let Some(host) = &self.exthost {
                host.notify_task_input(execution_id, &String::from_utf8_lossy(&replies));
            }
        }
        self.apply_task_problems(problems);
    }

    pub(super) fn on_task_close(
        &mut self,
        execution_id: &str,
        exit_code: Option<i32>,
        cx: &mut Context<Self>,
    ) {
        if self.task_execution_id.as_deref() == Some(execution_id) {
            self.finish_task_problem_output();
            if let Some(view) = self.terminal.as_mut() {
                view.exited = Some(exit_code.unwrap_or(0));
                view.session = None;
                view.selection_anchor = None;
                view.selection_head = None;
                view.menu_pos = None;
            }
            let id = self.task_execution_id.take();
            self.task_label = None;
            self.task_is_custom = false;
            self.task_is_background = false;
            if let Some(id) = id {
                if let Some(host) = &self.exthost {
                    host.notify_task_ended(&id, exit_code);
                }
                self.debug_prelaunch_task_exited(&id, exit_code, cx);
            }
            return;
        }
        let Some(index) = self
            .task_terminals
            .iter()
            .position(|terminal| terminal.execution_id == execution_id)
        else {
            return;
        };
        let problems = {
            let terminal = &mut self.task_terminals[index];
            if terminal.closed {
                return;
            }
            terminal.closed = true;
            let problems = terminal
                .problem_matcher
                .as_mut()
                .map(|matcher| matcher.finish())
                .unwrap_or_default();
            terminal.problem_matcher = None;
            terminal.view.exited = Some(exit_code.unwrap_or(0));
            terminal.view.session = None;
            terminal.view.selection_anchor = None;
            terminal.view.selection_head = None;
            terminal.view.menu_pos = None;
            problems
        };
        self.apply_task_problems(problems);
        if let Some(host) = &self.exthost {
            host.notify_task_ended(execution_id, exit_code);
        }
        self.debug_prelaunch_task_exited(execution_id, exit_code, cx);
    }

    pub(super) fn on_task_terminate(&mut self, execution_id: &str, cx: &mut Context<Self>) {
        if self.task_execution_id.as_deref() == Some(execution_id) {
            self.finish_task_problem_output();
            if let Some(view) = self.terminal.as_mut() {
                if let Some(session) = view.session.take() {
                    session.kill();
                }
                view.exited = Some(0);
            }
            let id = self.task_execution_id.take();
            self.task_label = None;
            self.task_is_custom = false;
            self.task_is_background = false;
            self.task_problem_matcher = None;
            if let Some(id) = id {
                if let Some(host) = &self.exthost {
                    host.notify_task_ended(&id, None);
                }
                self.debug_prelaunch_task_exited(&id, None, cx);
            }
            return;
        }
        let Some(index) = self
            .task_terminals
            .iter()
            .position(|terminal| terminal.execution_id == execution_id)
        else {
            return;
        };
        let problems = {
            let terminal = &mut self.task_terminals[index];
            if terminal.closed {
                return;
            }
            terminal.closed = true;
            let problems = terminal
                .problem_matcher
                .as_mut()
                .map(|matcher| matcher.finish())
                .unwrap_or_default();
            terminal.problem_matcher = None;
            if let Some(session) = terminal.view.session.take() {
                session.kill();
            }
            terminal.view.exited = Some(0);
            problems
        };
        self.apply_task_problems(problems);
        if let Some(host) = &self.exthost {
            host.notify_task_ended(execution_id, None);
        }
        self.debug_prelaunch_task_exited(execution_id, None, cx);
    }

    pub(super) fn on_terminal_event(
        &mut self,
        generation: u64,
        event: TerminalEvent,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .terminal
            .as_ref()
            .is_some_and(|view| view.generation == generation);
        if !current {
            if self
                .task_terminals
                .iter()
                .any(|terminal| terminal.view.generation == generation)
            {
                self.on_extra_terminal_event(generation, event, cx);
            } else {
                self.on_extra_ext_terminal_event(generation, event, cx);
            }
            return;
        }
        match event {
            TerminalEvent::Output(bytes) => {
                self.feed_terminal_bytes(&bytes);
            }
            TerminalEvent::Exited(code) => {
                if let Some(view) = self.terminal.as_mut() {
                    // A killed/closed terminal already has its exit status;
                    // the late waiter-thread event must not overwrite it.
                    if view.exited.is_some() {
                        return;
                    }
                    view.exited = Some(code.unwrap_or(-1));
                    view.session = None;
                }
                self.finish_task_problem_output();
                self.task_is_custom = false;
                self.task_is_background = false;
                let finished_task = self.task_execution_id.take();
                if finished_task.is_some() {
                    self.task_label = None;
                }
                if let Some(execution_id) = finished_task {
                    if let Some(host) = &self.exthost {
                        host.notify_task_ended(&execution_id, code);
                    }
                    self.debug_prelaunch_task_exited(&execution_id, code, cx);
                }
            }
        }
    }

    pub(super) fn on_extra_terminal_event(
        &mut self,
        generation: u64,
        event: TerminalEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .task_terminals
            .iter()
            .position(|terminal| terminal.view.generation == generation)
        else {
            return;
        };
        match event {
            TerminalEvent::Output(bytes) => {
                let replies = {
                    let terminal = &mut self.task_terminals[index];
                    if terminal.closed {
                        return;
                    }
                    terminal.view.model.feed(&bytes);
                    let replies = terminal.view.model.take_responses();
                    let max = terminal.view.model.scrollback_len();
                    terminal.view.scroll_back = terminal.view.scroll_back.min(max);
                    replies
                };
                if !replies.is_empty() {
                    if let Some(terminal) = self.task_terminals.get(index) {
                        if let Some(session) = &terminal.view.session {
                            session.write(&replies);
                        }
                    }
                }
                let problems = {
                    let terminal = &mut self.task_terminals[index];
                    terminal
                        .problem_matcher
                        .as_mut()
                        .map(|matcher| matcher.feed_bytes(&bytes))
                        .unwrap_or_default()
                };
                self.apply_task_problems(problems);
            }
            TerminalEvent::Exited(code) => {
                let (execution_id, problems) = {
                    let terminal = &mut self.task_terminals[index];
                    if terminal.closed {
                        return;
                    }
                    terminal.closed = true;
                    terminal.view.exited = Some(code.unwrap_or(-1));
                    terminal.view.session = None;
                    let problems = terminal
                        .problem_matcher
                        .as_mut()
                        .map(|matcher| matcher.finish())
                        .unwrap_or_default();
                    terminal.problem_matcher = None;
                    (terminal.execution_id.clone(), problems)
                };
                self.apply_task_problems(problems);
                if let Some(host) = &self.exthost {
                    host.notify_task_ended(&execution_id, code);
                }
                self.debug_prelaunch_task_exited(&execution_id, code, cx);
            }
        }
    }

    pub(crate) fn select_task_terminal(&mut self, index: usize) {
        if index >= self.task_terminals.len() {
            return;
        }
        let mut selected = self.task_terminals.remove(index);
        let old_view = self.terminal.replace(selected.view);
        let old_execution_id = self.task_execution_id.take();
        let old_label = self.task_label.take();
        let old_background = self.task_is_background;
        let old_custom = self.task_is_custom;
        let old_matcher = self.task_problem_matcher.take();
        let old_ext_id = self.ext_terminal_id.take();
        let old_ext_name = self.ext_terminal_name.take();
        let active = !selected.closed;
        self.task_execution_id = (active && !selected.execution_id.is_empty())
            .then(|| selected.execution_id.clone());
        self.task_label = (active && !selected.label.is_empty()).then(|| selected.label.clone());
        self.task_is_background = active && selected.is_background;
        self.task_is_custom = active && selected.is_custom;
        self.task_problem_matcher = if active {
            selected.problem_matcher.take()
        } else {
            None
        };
        if let Some(view) = old_view {
            if let Some(ext_id) = old_ext_id {
                self.ext_terminals.push(ExtTerminal {
                    id: ext_id,
                    name: old_ext_name.unwrap_or_else(|| "Terminal".to_string()),
                    view,
                });
            } else {
                let label = old_label.unwrap_or_else(|| {
                    if old_execution_id.is_none() {
                        "Terminal".to_string()
                    } else {
                        "Task".to_string()
                    }
                });
                self.task_terminals.push(TaskTerminal {
                    execution_id: old_execution_id.unwrap_or_default(),
                    label,
                    is_background: old_background,
                    is_custom: old_custom,
                    closed: view.exited.is_some(),
                    problem_matcher: old_matcher,
                    view,
                });
            }
        }
        self.ext_terminal_id = None;
        self.ext_terminal_name = None;
        self.terminal_profile_name = None;
    }

    fn on_extra_ext_terminal_event(
        &mut self,
        generation: u64,
        event: TerminalEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .ext_terminals
            .iter()
            .position(|terminal| terminal.view.generation == generation)
        else {
            return;
        };
        match event {
            TerminalEvent::Output(bytes) => {
                let replies = {
                    let terminal = &mut self.ext_terminals[index];
                    terminal.view.model.feed(&bytes);
                    let replies = terminal.view.model.take_responses();
                    let max = terminal.view.model.scrollback_len();
                    terminal.view.scroll_back = terminal.view.scroll_back.min(max);
                    replies
                };
                if !replies.is_empty() {
                    if let Some(terminal) = self.ext_terminals.get(index) {
                        if let Some(session) = &terminal.view.session {
                            session.write(&replies);
                        }
                    }
                }
            }
            TerminalEvent::Exited(code) => {
                if let Some(terminal) = self.ext_terminals.get_mut(index) {
                    terminal.view.exited = Some(code.unwrap_or(-1));
                    terminal.view.session = None;
                }
            }
        }
        cx.notify();
    }

    /// Report DECSET 1004 focus changes to the primary terminal's child.
    /// Called from the workbench render pass so every focus transition is
    /// observed without instrumenting each focus assignment site.
    pub(super) fn sync_terminal_focus_reporting(&mut self) {
        let report = {
            let Some(view) = self.terminal.as_mut() else {
                return;
            };
            let focused = self.focus == FocusArea::Terminal;
            if !view.model.focus_reporting() {
                view.focus_reported = false;
                return;
            }
            if view.focus_reported == focused {
                return;
            }
            view.focus_reported = focused;
            focused
        };
        self.write_terminal_input(if report { b"\x1b[I" } else { b"\x1b[O" });
    }

    fn terminal_mouse_report(&mut self, event: TerminalMouseEvent) -> bool {
        let Some(bytes) = self
            .terminal
            .as_ref()
            .and_then(|view| view.model.encode_mouse_event(event))
        else {
            return false;
        };
        if let Some(view) = self.terminal.as_mut() {
            view.menu_pos = None;
            view.scroll_back = 0;
            view.selecting = false;
        }
        let wrote = self.write_terminal_input(&bytes);
        if wrote {
            self.focus = FocusArea::Terminal;
        }
        wrote
    }

    fn terminal_mouse_cell_at(
        &self,
        e_position: Point<Pixels>,
        window: &Window,
        term_char_w: f32,
    ) -> Option<(usize, usize)> {
        let view = self.terminal.as_ref()?;
        let bounds = window.bounds_of("terminal")?;
        let rel_x = e_position.x.0 - bounds.origin.x;
        let rel_y = e_position.y.0 - bounds.origin.y;
        let row = ((rel_y / TERM_LINE_H).floor().max(0.0) as usize)
            .min(view.rows.saturating_sub(1));
        let col = ((rel_x / term_char_w.max(1.0)).floor().max(0.0) as usize)
            .min(view.cols.saturating_sub(1));
        Some((row, col))
    }

    fn write_terminal_input(&mut self, bytes: &[u8]) -> bool {
        let custom_id = if self.task_is_custom {
            self.task_execution_id.clone()
        } else {
            None
        };
        let mut pty_id = None;
        let mut wrote = false;
        if let Some(view) = self.terminal.as_mut() {
            if let Some(session) = &view.session {
                session.write(bytes);
                wrote = true;
            } else if view.ext_pty_id.is_some() {
                pty_id = view.ext_pty_id;
            }
            if custom_id.is_some() || pty_id.is_some() {
                view.scroll_back = 0;
            }
        }
        if let Some(id) = pty_id {
            if let Some(host) = &self.exthost {
                wrote |= host.terminal_pty_input(id, String::from_utf8_lossy(bytes).into_owned());
            }
        }
        if let Some(id) = custom_id {
            if let Some(host) = &self.exthost {
                wrote |= host.notify_task_input(&id, &String::from_utf8_lossy(bytes));
            }
        }
        wrote
    }

    pub(super) fn on_ext_pty_write(&mut self, id: i64, data: &str) {
        let mut replies: Vec<u8> = Vec::new();
        let mut matched = false;
        if let Some(view) = self.terminal.as_mut() {
            if view.ext_pty_id == Some(id) && view.exited.is_none() {
                view.model.feed(data.as_bytes());
                replies = view.model.take_responses();
                let max = view.model.scrollback_len();
                view.scroll_back = view.scroll_back.min(max);
                matched = true;
            }
        }
        if !matched {
            if let Some(terminal) = self
                .ext_terminals
                .iter_mut()
                .find(|terminal| terminal.view.ext_pty_id == Some(id))
            {
                let view = &mut terminal.view;
                if view.exited.is_none() {
                    view.model.feed(data.as_bytes());
                    replies = view.model.take_responses();
                    let max = view.model.scrollback_len();
                    view.scroll_back = view.scroll_back.min(max);
                }
            }
        }
        if !replies.is_empty() {
            if let Some(host) = &self.exthost {
                host.terminal_pty_input(id, String::from_utf8_lossy(&replies).into_owned());
            }
        }
    }

    pub(super) fn on_ext_pty_exit(&mut self, id: i64, code: Option<i32>) {
        let mut matched = false;
        if let Some(view) = self.terminal.as_mut() {
            if view.ext_pty_id == Some(id) {
                view.exited = Some(code.unwrap_or(-1));
                matched = true;
            }
        }
        if !matched {
            if let Some(terminal) = self
                .ext_terminals
                .iter_mut()
                .find(|terminal| terminal.view.ext_pty_id == Some(id))
            {
                terminal.view.exited = Some(code.unwrap_or(-1));
            }
        }
    }

    pub fn terminal_selection_range(&self) -> Option<((usize, usize), (usize, usize))> {
        let view = self.terminal.as_ref()?;
        let a = view.selection_anchor?;
        let b = view.selection_head?;
        if a == b {
            return None;
        }
        if a <= b {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    pub fn terminal_selected_text(&self) -> Option<String> {
        let view = self.terminal.as_ref()?;
        let ((sr, sc), (er, ec)) = self.terminal_selection_range()?;
        let mut lines = Vec::new();
        for row_idx in sr..=er {
            let Some(row) = view.model.row_at(row_idx) else {
                continue;
            };
            let start_col = if row_idx == sr { sc } else { 0 };
            let end_col = if row_idx == er {
                ec.min(row.len().saturating_sub(1))
            } else {
                row.len().saturating_sub(1)
            };
            if start_col > end_col || start_col >= row.len() {
                lines.push(String::new());
                continue;
            }
            let end_col = end_col.min(row.len().saturating_sub(1));
            let text: String = row[start_col..=end_col]
                .iter()
                .map(|c| c.ch)
                .collect();
            lines.push(text.trim_end().to_string());
        }
        let result = lines.join("\n");
        if result.trim().is_empty() {
            None
        } else {
            Some(result)
        }
    }

    fn terminal_copy_selection(&mut self, window: &mut Window) -> bool {
        let Some(text) = self.terminal_selected_text() else {
            return false;
        };
        window.write_clipboard(&text);
        self.status_message = Some("Copied terminal selection".into());
        true
    }

    fn terminal_paste_clipboard(&mut self, window: &mut Window) -> bool {
        let Some(text) = window.read_clipboard() else {
            return false;
        };
        let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
        if self.task_is_custom && self.task_execution_id.is_some() {
            if self.write_terminal_input(normalized.as_bytes()) {
                if let Some(view) = self.terminal.as_mut() {
                    view.scroll_back = 0;
                    view.selection_anchor = None;
                    view.selection_head = None;
                    view.menu_pos = None;
                }
                return true;
            }
            return false;
        }
        let target = self
            .terminal
            .as_ref()
            .map(|view| (view.session.is_some(), view.ext_pty_id.is_some(), view.model.bracketed_paste));
        if let Some((has_session, has_pty, bracketed)) = target {
            if has_session || has_pty {
                let payload = if bracketed {
                    format!("\x1b[200~{normalized}\x1b[201~")
                } else {
                    normalized
                };
                if self.write_terminal_input(payload.as_bytes()) {
                    if let Some(view) = self.terminal.as_mut() {
                        view.selection_anchor = None;
                        view.selection_head = None;
                        view.menu_pos = None;
                    }
                    return true;
                }
            }
        }
        false
    }

    fn terminal_select_all(&mut self) {
        if let Some(view) = self.terminal.as_mut() {
            let total = view.model.scrollback_len() + view.model.rows();
            if total > 0 {
                view.selection_anchor = Some((0, 0));
                view.selection_head =
                    Some((total - 1, view.cols.saturating_sub(1).min(view.model.cols().saturating_sub(1))));
                view.scroll_back = 0;
            }
            view.menu_pos = None;
        }
    }

    fn terminal_clear(&mut self) {
        if let Some(view) = self.terminal.as_mut() {
            view.model.clear_all();
            view.scroll_back = 0;
            view.selection_anchor = None;
            view.selection_head = None;
            view.menu_pos = None;
        }
        self.reset_terminal_search_cache();
    }

    fn terminal_kill(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.task_execution_id.clone() {
            self.on_task_terminate(&id, cx);
        }
        let mut pty_id = None;
        if let Some(view) = self.terminal.as_mut() {
            if let Some(session) = view.session.take() {
                session.kill();
            }
            pty_id = view.ext_pty_id.take();
            view.exited = Some(0);
            view.selection_anchor = None;
            view.selection_head = None;
            view.menu_pos = None;
        }
        if let Some(id) = pty_id {
            if let Some(host) = &self.exthost {
                host.terminal_pty_close(id);
            }
        }
        self.ext_terminal_id = None;
        self.ext_terminal_name = None;
        self.terminal_profile_name = None;
        self.reset_terminal_search_cache();
    }

    // ---- terminal find ------------------------------------------------------

    pub(super) fn open_terminal_search(&mut self, cx: &mut Context<Self>) {
        self.panel_visible = true;
        self.panel_tab = PanelTab::Terminal;
        self.ensure_terminal(cx);
        self.focus = FocusArea::Terminal;
        self.terminal_search.open = true;
        self.refresh_terminal_search();
        self.scroll_to_terminal_search_index();
        cx.notify();
    }

    pub(super) fn close_terminal_search(&mut self) {
        self.terminal_search.open = false;
        self.focus = FocusArea::Terminal;
    }

    /// Drop cached search matches after the underlying terminal is replaced,
    /// cleared or killed so stale row indices can never be highlighted.
    pub(super) fn reset_terminal_search_cache(&mut self) {
        self.terminal_search.cache = None;
        self.terminal_search.matches.clear();
        self.terminal_search.index = 0;
    }

    pub(super) fn refresh_terminal_search(&mut self) {
        let Some(view) = self.terminal.as_ref() else {
            self.reset_terminal_search_cache();
            return;
        };
        if !self.terminal_search.open || self.terminal_search.query.is_empty() {
            self.terminal_search.matches.clear();
            self.terminal_search.index = 0;
            self.terminal_search.cache = None;
            return;
        }
        let generation = view.generation;
        let revision = view.model.revision();
        let case_sensitive = self.terminal_search.case_sensitive;
        let cache_hit = self.terminal_search.cache.as_ref().is_some_and(|cache| {
            cache.generation == generation
                && cache.revision == revision
                && cache.case_sensitive == case_sensitive
                && cache.query == self.terminal_search.query
        });
        if cache_hit {
            if !self.terminal_search.matches.is_empty() {
                self.terminal_search.index = self
                    .terminal_search
                    .index
                    .min(self.terminal_search.matches.len() - 1);
            } else {
                self.terminal_search.index = 0;
            }
            return;
        }
        let matches = view.model.search_matches(
            &self.terminal_search.query,
            case_sensitive,
            TERMINAL_SEARCH_LIMIT,
        );
        let query = self.terminal_search.query.clone();
        self.terminal_search.matches = matches;
        self.terminal_search.cache = Some(super::TerminalSearchCache {
            generation,
            revision,
            query,
            case_sensitive,
        });
        if self.terminal_search.matches.is_empty() {
            self.terminal_search.index = 0;
        } else {
            self.terminal_search.index = self
                .terminal_search
                .index
                .min(self.terminal_search.matches.len() - 1);
        }
    }

    pub(super) fn scroll_to_terminal_search_index(&mut self) {
        let Some(row) = self
            .terminal_search
            .matches
            .get(self.terminal_search.index)
            .map(|m| m.row)
        else {
            return;
        };
        let Some(view) = self.terminal.as_mut() else {
            return;
        };
        let total = view.model.scrollback_len() + view.model.rows();
        let rows = view.rows.max(1);
        let max_back = total.saturating_sub(rows);
        let back = view.scroll_back.min(max_back);
        let bottom = total.saturating_sub(back);
        let start = bottom.saturating_sub(rows);
        if row < start {
            view.scroll_back = total.saturating_sub(row + rows).min(max_back);
        } else if row >= bottom {
            view.scroll_back = total.saturating_sub(row + 1).min(max_back);
        }
        view.menu_pos = None;
    }

    pub(super) fn terminal_search_step(&mut self, delta: isize) {
        self.refresh_terminal_search();
        let len = self.terminal_search.matches.len();
        if len == 0 {
            self.terminal_search.index = 0;
            return;
        }
        let current = self.terminal_search.index.min(len - 1) as isize;
        self.terminal_search.index = (current + delta).rem_euclid(len as isize) as usize;
        self.scroll_to_terminal_search_index();
    }

    pub(super) fn toggle_terminal_search_case(&mut self) {
        self.terminal_search.case_sensitive = !self.terminal_search.case_sensitive;
        self.terminal_search.index = 0;
        self.refresh_terminal_search();
        self.scroll_to_terminal_search_index();
    }

    pub(super) fn terminal_search_key(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers.clone();
        if mods.alt && !mods.control && key.eq_ignore_ascii_case("c") {
            self.toggle_terminal_search_case();
            cx.notify();
            return;
        }
        let mut changed = false;
        match key {
            "Escape" => {
                self.close_terminal_search();
            }
            "Return" | "KP_Enter" => {
                if mods.shift {
                    self.terminal_search_step(-1);
                } else {
                    self.terminal_search_step(1);
                }
            }
            "F3" => {
                if mods.shift {
                    self.terminal_search_step(-1);
                } else {
                    self.terminal_search_step(1);
                }
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    super::delete_word_backward(&mut self.terminal_search.query);
                } else {
                    self.terminal_search.query.pop();
                }
                self.terminal_search.index = 0;
                changed = true;
            }
            "space" if !mods.control && !mods.alt => {
                self.terminal_search.query.push(' ');
                self.terminal_search.index = 0;
                changed = true;
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            self.terminal_search.query.push_str(ch);
                            self.terminal_search.index = 0;
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            self.refresh_terminal_search();
            self.scroll_to_terminal_search_index();
        }
        let _ = window;
        cx.notify();
    }

    // ---- terminal input -----------------------------------------------------

    pub(super) fn terminal_key(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let lower = key.to_ascii_lowercase();
        let mods = e.keystroke.modifiers.clone();

        // VS Code terminal clipboard interactions:
        // - Ctrl+C copies when there is a selection, otherwise sends SIGINT.
        // - Ctrl+Shift+C / Ctrl+Insert copy the selection when present.
        // - Ctrl+V / Ctrl+Shift+V / Shift+Insert paste.
        let copy_shortcut = (mods.control && mods.shift && lower == "c")
            || (mods.control && key == "Insert");
        if copy_shortcut {
            if self.terminal_copy_selection(window) {
                cx.notify();
            }
            return;
        }
        let plain_ctrl_c = mods.control && !mods.alt && !mods.shift && lower == "c";
        if plain_ctrl_c && self.terminal_copy_selection(window) {
            cx.notify();
            return;
        }
        let paste_shortcut = (mods.control && !mods.alt && lower == "v")
            || (mods.control && mods.shift && lower == "v")
            || (mods.shift && lower == "insert");
        if paste_shortcut {
            self.terminal_paste_clipboard(window);
            cx.notify();
            return;
        }

        if let Some(view) = self.terminal.as_mut() {
            view.selection_anchor = None;
            view.selection_head = None;
            view.menu_pos = None;
        }
        let modified_arrow = mods.control || mods.alt || mods.shift;
        let param = 1
            + if mods.shift { 1 } else { 0 }
            + if mods.alt { 2 } else { 0 }
            + if mods.control { 4 } else { 0 };
        let csi = |letter: &str| -> Vec<u8> {
            if modified_arrow {
                format!("\x1b[1;{param}{letter}").into_bytes()
            } else {
                format!("\x1b[{letter}").into_bytes()
            }
        };
        let tilde = |code: &str| -> Vec<u8> {
            if modified_arrow {
                format!("\x1b[{code};{param}~").into_bytes()
            } else {
                format!("\x1b[{code}~").into_bytes()
            }
        };

        let bytes: Option<Vec<u8>> = match key {
            "Return" | "KP_Enter" => Some(b"\r".to_vec()),
            "BackSpace" => {
                if mods.alt {
                    Some(vec![0x1b, 0x7f])
                } else if mods.control {
                    Some(vec![0x08])
                } else {
                    Some(vec![0x7f])
                }
            }
            "Tab" => Some(if mods.shift {
                b"\x1b[Z".to_vec()
            } else {
                b"\t".to_vec()
            }),
            "ISO_Left_Tab" | "BackTab" => Some(b"\x1b[Z".to_vec()),
            "Escape" => Some(vec![0x1b]),
            "Insert" => Some(tilde("2")),
            "Delete" => Some(tilde("3")),
            "Up" => Some(csi("A")),
            "Down" => Some(csi("B")),
            "Right" => Some(csi("C")),
            "Left" => Some(csi("D")),
            "Home" => Some(csi("H")),
            "End" => Some(csi("F")),
            "Prior" | "Page_Up" => Some(tilde("5")),
            "Next" | "Page_Down" => Some(tilde("6")),
            "F1" | "F2" | "F3" | "F4" => {
                let code = match key {
                    "F1" => b"OP".as_slice(),
                    "F2" => b"OQ".as_slice(),
                    "F3" => b"OR".as_slice(),
                    _ => b"OS".as_slice(),
                };
                Some(code.to_vec())
            }
            "F5" => Some(b"\x1b[15~".to_vec()),
            "F6" => Some(b"\x1b[17~".to_vec()),
            "F7" => Some(b"\x1b[18~".to_vec()),
            "F8" => Some(b"\x1b[19~".to_vec()),
            "F9" => Some(b"\x1b[20~".to_vec()),
            "F10" => Some(b"\x1b[21~".to_vec()),
            "F11" => Some(b"\x1b[23~".to_vec()),
            "F12" => Some(b"\x1b[24~".to_vec()),
            "space" if !mods.control && !mods.alt => Some(vec![b' ']),
            _ => {
                if mods.control && !mods.alt {
                    match lower.as_str() {
                        "c" => Some(vec![0x03]),
                        "d" => Some(vec![0x04]),
                        "l" => Some(vec![0x0c]),
                        "z" => Some(vec![0x1a]),
                        "a" => Some(vec![0x01]),
                        "e" => Some(vec![0x05]),
                        "u" => Some(vec![0x15]),
                        "k" => Some(vec![0x0b]),
                        "w" => Some(vec![0x17]),
                        "backspace" => Some(vec![0x08]),
                        _ => None,
                    }
                } else if !mods.control {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            let mut v = Vec::new();
                            if mods.alt {
                                v.push(0x1b);
                            }
                            v.extend_from_slice(ch.as_bytes());
                            Some(v)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        };
        if let Some(bytes) = bytes {
            self.write_terminal_input(&bytes);
        }
        cx.notify();
    }

    pub(super) fn shell_label_for_default(&self) -> String {
        self.terminal_shell_label()
    }

    fn terminal_shell_label(&self) -> String {
        let raw = self
            .settings
            .terminal_shell
            .clone()
            .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| {
                if cfg!(windows) {
                    "cmd.exe".to_string()
                } else {
                    "/bin/sh".to_string()
                }
            });
        let first = raw.split_whitespace().next().unwrap_or("sh");
        std::path::Path::new(first)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| first.to_string())
    }

    // ---- panel rendering ----------------------------------------------------

    pub(super) fn render_panel(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> Div {
        if self.panel_tab == PanelTab::Extension {
            let valid = self.ext_panel_container.as_deref().is_some_and(|id| {
                self.ext_view_containers
                    .iter()
                    .any(|container| container.id == id && container.location == "panel")
            });
            if !valid {
                if let Some(container) = self
                    .ext_view_containers
                    .iter()
                    .find(|container| container.location == "panel")
                {
                    self.ext_panel_container = Some(container.id.clone());
                } else {
                    self.ext_panel_container = None;
                    self.panel_tab = PanelTab::Output;
                }
            }
        }
        let total_diags: usize = self
            .diagnostics
            .values()
            .chain(self.task_diagnostics.values())
            .map(|v| v.len())
            .sum();
        let tab_btn = |id: &'static str,
                       tab: PanelTab,
                       glyph: Option<&'static str>,
                       label: String,
                       cx: &mut Context<Self>| {
            let active = self.panel_tab == tab;
            let class = if active {
                "panel-tab active"
            } else {
                "panel-tab"
            };
            let mut el = div()
                .id(id)
                .class(class)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.debug_cancel_console_completions();
                        this.chat_participant_menu_open = false;
                        this.chat_mode_menu_open = false;
                        this.chat_model_menu_open = false;
                        this.panel_tab = tab;
                        match tab {
                            PanelTab::Terminal => {
                                this.ensure_terminal(cx);
                                this.focus = FocusArea::Terminal;
                            }
                            PanelTab::DebugConsole => {
                                this.focus = FocusArea::DebugConsole;
                            }
                            PanelTab::Chat => {
                                this.focus = FocusArea::Chat;
                            }
                            _ => {
                                if matches!(
                                    this.focus,
                                    FocusArea::Terminal | FocusArea::DebugConsole | FocusArea::Chat
                                ) {
                                    this.focus = FocusArea::Editor;
                                }
                            }
                        }
                        cx.notify();
                    }),
                );
            if let Some(glyph) = glyph {
                el = el.child(icons::icon(glyph));
            }
            el.child(label)
        };

        let mut header = div()
            .class("panel-header")
            .child(tab_btn(
                "panel-tab-problems",
                PanelTab::Problems,
                None,
                format!("Problems {total_diags}"),
                cx,
            ))
            .child(tab_btn(
                "panel-tab-output",
                PanelTab::Output,
                None,
                "Output".to_string(),
                cx,
            ))
            .child(tab_btn(
                "panel-tab-chat",
                PanelTab::Chat,
                None,
                "Chat".to_string(),
                cx,
            ));
        let ext_panel_containers: Vec<_> = self
            .ext_view_containers
            .iter()
            .filter(|container| container.location == "panel")
            .cloned()
            .collect();
        for container in ext_panel_containers {
            let container_id = container.id.clone();
            let active = self.panel_tab == PanelTab::Extension
                && self.ext_panel_container.as_deref() == Some(container_id.as_str());
            let class = if active {
                "panel-tab active ext-panel-tab"
            } else {
                "panel-tab ext-panel-tab"
            };
            let mut tab_label = div().class("ext-tab-label");
            if let Some(icon) = self.extension_icon_el(
                container.icon.as_deref(),
                container.icon_name.as_deref(),
                container.extension.as_deref(),
                "ext-tab-mask",
            ) {
                tab_label = tab_label.child(div().class("ext-tab-icon").child(icon));
            }
            tab_label = tab_label.child(span().child(container.title.clone()));
            let cid_click = container_id.clone();
            header = header.child(
                div()
                    .id(format!("panel-tab-ext-{container_id}"))
                    .class(class)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.debug_cancel_console_completions();
                            this.chat_participant_menu_open = false;
                            this.chat_mode_menu_open = false;
                            this.chat_model_menu_open = false;
                            this.panel_tab = PanelTab::Extension;
                            this.ext_panel_container = Some(cid_click.clone());
                            if matches!(
                                this.focus,
                                FocusArea::Terminal | FocusArea::DebugConsole | FocusArea::Chat
                            ) {
                                this.focus = FocusArea::Editor;
                            }
                            cx.notify();
                        }),
                    )
                    .child(tab_label),
            );
        }
        if self.debug.has_console() {
            let debug_active = self.panel_tab == PanelTab::DebugConsole;
            let debug_tab_class = if debug_active {
                "panel-tab active"
            } else {
                "panel-tab"
            };
            header = header.child(
                div()
                    .id("panel-tab-debug")
                    .class(debug_tab_class)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.debug_cancel_console_completions();
                            this.panel_tab = PanelTab::DebugConsole;
                            this.focus = FocusArea::DebugConsole;
                            cx.notify();
                        }),
                    )
                    .child(
                        span()
                            .id("panel-tab-debug-console")
                            .class("panel-tab-inner")
                            .child("Debug Console"),
                    ),
            );
        }
        let terminal_tab_label = self
            .ext_terminal_name
            .clone()
            .or_else(|| self.terminal_profile_name.clone())
            .unwrap_or_else(|| self.terminal_shell_label());
        header = header
            .child(tab_btn(
                "panel-tab-terminal",
                PanelTab::Terminal,
                Some(icons::TERMINAL),
                terminal_tab_label,
                cx,
            ))
            .child(div().class("panel-spacer"));
        if self.panel_tab == PanelTab::DebugConsole {
            header = header.child(
                div()
                    .id("panel-debug-clear")
                    .class("panel-action")
                    .title("Clear Console")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.debug.clear_output();
                            this.debug.console_input.clear();
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::CLEAR_ALL)),
            );
        }
        if self.panel_tab == PanelTab::Terminal {
            header = header.child(
                div()
                    .id("panel-terminal-find")
                    .class("panel-action")
                    .title("Find in Terminal")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.open_terminal_search(cx);
                        }),
                    )
                    .child(icons::icon(icons::SEARCH)),
            );
            header = header.child(
                div()
                    .id("panel-terminal-new")
                    .class("panel-action")
                    .title("New Terminal")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.restart_terminal(cx);
                            this.focus = FocusArea::Terminal;
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::ADD)),
            );
            header = header.child(
                div()
                    .id("panel-terminal-split")
                    .class("panel-action")
                    .title("Split Terminal")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.status_message =
                                Some("Split terminals are not available yet".to_string());
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::SPLIT_HORIZONTAL)),
            );
            header = header.child(
                div()
                    .id("panel-terminal-clear")
                    .class("panel-action")
                    .title("Clear Terminal")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.terminal_clear();
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::CLEAR_ALL)),
            );
            if self.terminal.is_some() {
                header = header.child(
                    div()
                        .id("panel-terminal-kill")
                        .class("panel-action")
                        .title("Kill Terminal")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.terminal_kill(cx);
                                cx.notify();
                            }),
                        )
                        .child(icons::icon(icons::TRASH)),
                );
            }
            header = header.child(
                div()
                    .id("panel-terminal-restart")
                    .class("panel-action")
                    .title("Restart Terminal")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.restart_terminal(cx);
                            this.focus = FocusArea::Terminal;
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::REFRESH)),
            );
        }
        if self.panel_tab == PanelTab::Output {
            let channel_label = self.active_output_channel_name().to_string();
            header = header.child(
                div()
                    .id("panel-output-channel")
                    .class("panel-action panel-output-channel")
                    .title("Select Output Channel")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.output_channel_menu_open = !this.output_channel_menu_open;
                            cx.notify();
                        }),
                    )
                    .child(span().class("output-channel-label").child(channel_label))
                    .child(icons::icon(icons::CHEVRON_DOWN)),
            );
            let filter_active = !self.output_filter.is_empty();
            header = header.child(
                div()
                    .id("panel-output-filter")
                    .class(if filter_active {
                        "panel-action active"
                    } else {
                        "panel-action"
                    })
                    .title("Filter Output")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            let value = this.output_filter.clone();
                            this.open_input(InputPurpose::OutputFilter, "Filter Output", &value);
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::SEARCH)),
            );
            let timestamps_active = self.output_timestamps;
            header = header.child(
                div()
                    .id("panel-output-timestamps")
                    .class(if timestamps_active {
                        "panel-action active"
                    } else {
                        "panel-action"
                    })
                    .title("Toggle Timestamps")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_output_timestamps();
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::HISTORY)),
            );
            let wrap_active = self.output_word_wrap;
            header = header.child(
                div()
                    .id("panel-output-wrap")
                    .class(if wrap_active {
                        "panel-action active"
                    } else {
                        "panel-action"
                    })
                    .title("Toggle Word Wrap")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_output_word_wrap();
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::WORD_WRAP)),
            );
            let locked = self.output_scroll_locked;
            header = header.child(
                div()
                    .id("panel-output-lock")
                    .class(if locked {
                        "panel-action active"
                    } else {
                        "panel-action"
                    })
                    .title(if locked {
                        "Unlock Scrolling"
                    } else {
                        "Lock Scrolling"
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_output_scroll_lock();
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(if locked { icons::LOCK } else { icons::UNLOCK })),
            );
            let level_label = self.output_level_filter.label();
            header = header.child(
                div()
                    .id("panel-output-level")
                    .class("panel-action panel-output-level")
                    .title("Cycle Output Level Filter")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.cycle_output_level_filter();
                            cx.notify();
                        }),
                    )
                    .child(level_label),
            );
            if self.active_output_channel_name() != DEFAULT_OUTPUT_CHANNEL {
                let active_name = self.active_output_channel_name().to_string();
                header = header.child(
                    div()
                        .id("panel-output-remove")
                        .class("panel-action")
                        .title("Remove Output Channel")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.remove_output_channel(&active_name);
                                cx.notify();
                            }),
                        )
                        .child(icons::icon(icons::TRASH)),
                );
            }
            header = header.child(
                div()
                    .id("panel-output-clear")
                    .class("panel-action")
                    .title("Clear Output")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.clear_active_output_channel();
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::CLEAR_ALL)),
            );
        }
        let maximized = self.panel_maximized;
        header = header.child(
            div()
                .id("panel-maximize")
                .class("panel-action")
                .title(if maximized {
                    "Restore Panel Size"
                } else {
                    "Maximize Panel Size"
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_maximized_panel();
                        cx.notify();
                    }),
                )
                .child(icons::icon(if maximized { icons::CHEVRON_DOWN } else { icons::CHEVRON_UP })),
        );
        header = header.child(
            div()
                .id("panel-close")
                .class("panel-action")
                .title("Close Panel")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.hide_panel();
                        if matches!(this.focus, FocusArea::Terminal | FocusArea::DebugConsole | FocusArea::Chat) {
                            this.focus = FocusArea::Editor;
                        }
                        cx.notify();
                    }),
                )
                .child(icons::icon(icons::CLOSE)),
        );

        let body = match self.panel_tab {
            PanelTab::Problems => self.render_problems_body(cx),
            PanelTab::Output => self.render_output_body(cx),
            PanelTab::DebugConsole => self.render_debug_console_body(cx),
            PanelTab::Terminal => self.render_terminal_body(cx),
            PanelTab::Chat => self.render_chat_body(cx),
            PanelTab::Extension => {
                let container = self
                    .ext_panel_container
                    .clone()
                    .or_else(|| {
                        self.ext_view_containers
                            .iter()
                            .find(|container| container.location == "panel")
                            .map(|container| container.id.clone())
                    })
                    .unwrap_or_default();
                let views = self.render_ext_container_views(&container, cx);
                div()
                    .id("panel-body")
                    .class("panel-body ext-panel-body")
                    .child(views)
            }
        };
        div()
            .class("panel")
            .h(px(self.panel_h))
            .child(header)
            .child(body)
    }

    fn render_problems_body(&mut self, cx: &mut Context<Self>) -> Div {
        let mut items: Vec<(PathBuf, crate::services::lsp::Diagnostic)> = Vec::new();
        for (path, list) in self.diagnostics.iter().chain(self.task_diagnostics.iter()) {
            for diag in list {
                items.push((path.clone(), diag.clone()));
            }
        }
        items.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.range.start.line.cmp(&b.1.range.start.line))
                .then(a.1.range.start.character.cmp(&b.1.range.start.character))
                .then(a.1.severity_code().cmp(&b.1.severity_code()))
        });
        let mut body = div().id("panel-body").class("panel-body");
        if items.is_empty() {
            return body.child(
                div()
                    .class("panel-empty")
                    .child("No problems have been detected in the workspace."),
            );
        }
        for (i, (path, diag)) in items.into_iter().take(500).enumerate() {
            let sev = diag.severity_code();
            let icon = match sev {
                1 => icons::ERROR,
                2 => icons::WARNING,
                3 => icons::INFO,
                _ => icons::CIRCLE_OUTLINE,
            };
            let line = diag.range.start.line as usize;
            let utf16 = diag.range.start.character;
            let rel = self.rel_path(&path);
            let target = path.clone();
            body = body.child(
                div()
                    .id(format!("problem-row-{i}"))
                    .class(format!("problem-row sev-row-{sev}"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.with_cursor_history(|this| {
                                this.load_file(&target);
                                if let Some(idx) = this.active {
                                    let line = line
                                        .min(this.docs[idx].doc.line_count().saturating_sub(1));
                                    let line_text = this.docs[idx].doc.line(line).into_owned();
                                    let col = char_col_from_utf16(&line_text, utf16);
                                    this.docs[idx]
                                        .doc
                                        .set_cursor(Position::new(line, col), false);
                                    this.docs[idx].scroll_y =
                                        (line as f32 * super::LINE_H - 80.0).max(0.0);
                                    this.clamp_scroll();
                                    this.ensure_cursor_visible();
                                    this.focus = FocusArea::Editor;
                                }
                            });
                            cx.notify();
                        }),
                    )
                    .child(span().class(format!("problem-icon sev-{sev} codicon")).child(icon))
                    .child(span().class("problem-message").child(diag.message.clone()))
                    .child(span().class("problem-location").child(format!(
                        "{}:{}",
                        rel,
                        line + 1
                    ))),
            );
        }
        body
    }

    fn render_debug_console_body(&mut self, cx: &mut Context<Self>) -> Div {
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
                        .class("output-line debug-output-line debug-console-line")
                        .child(line.clone()),
                );
            }
        }
        let focused = self.focus == FocusArea::DebugConsole;
        if !focused && self.debug.console_completions.is_some() {
            self.debug_cancel_console_completions();
        }
        let mut suggestions: Option<Div> = None;
        if focused {
            if let Some(state) = self.debug.console_completions.clone() {
                let mut list = div()
                    .id("debug-console-completions")
                    .class("debug-console-suggest");
                if state.filtered.is_empty() {
                    list = list
                        .child(div().class("completion-empty").child("No suggestions"));
                } else {
                    let selected = state.selected.min(state.filtered.len() - 1);
                    let start = selected
                        .saturating_sub(4)
                        .min(state.filtered.len().saturating_sub(8));
                    let end = (start + 8).min(state.filtered.len());
                    for pos in start..end {
                        let item_index = state.filtered[pos];
                        let item = &state.items[item_index];
                        let class = if pos == selected {
                            "completion-row active"
                        } else {
                            "completion-row"
                        };
                        let mut row = div()
                            .id(format!("debug-completion-row-{item_index}"))
                            .class(class)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.debug_accept_console_completion(item_index, cx);
                                }),
                            );
                        if !item.kind.is_empty() {
                            row = row
                                .child(span().class("completion-kind").child(item.kind.clone()));
                        }
                        row = row
                            .child(span().class("completion-label").child(item.label.clone()));
                        if !item.detail.is_empty() {
                            row = row
                                .child(span().class("completion-detail").child(item.detail.clone()));
                        }
                        list = list.child(row);
                    }
                }
                suggestions = Some(list);
            }
        }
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
                    cx.stop_propagation();
                    this.focus = FocusArea::DebugConsole;
                    cx.notify();
                }),
            )
            .child(span().class("debug-console-prompt").child(">"))
            .child(input);
        let mut body = div()
            .id("panel-body")
            .class("panel-body panel-output panel-debug-console debug-console")
            .child(lines);
        if let Some(suggestions) = suggestions {
            body = body.child(suggestions);
        }
        body.child(row)
    }

    fn render_output_body(&self, cx: &mut Context<Self>) -> Div {
        let mut body = div().id("panel-body").class("panel-body panel-output");
        if self.output_channel_menu_open {
            let active = self.active_output_channel_name().to_string();
            let mut menu = div().id("output-channel-menu").class("output-channel-menu");
            for (idx, channel) in self.output_channels.iter().enumerate() {
                let name = channel.name.clone();
                let selected = name == active;
                let class = if selected {
                    "output-channel-item selected"
                } else {
                    "output-channel-item"
                };
                menu = menu.child(
                    div()
                        .id(format!("output-channel-{idx}"))
                        .class(class)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.select_output_channel(&name);
                                cx.notify();
                            }),
                        )
                        .child(channel.name.clone()),
                );
            }
            body = body.child(menu);
        }
        if !self.output_filter.is_empty() {
            let filter = self.output_filter.clone();
            body = body.child(
                div()
                    .id("output-filter-banner")
                    .class("output-filter-banner")
                    .title("Edit Output Filter")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            let value = this.output_filter.clone();
                            this.open_input(InputPurpose::OutputFilter, "Filter Output", &value);
                            cx.notify();
                        }),
                    )
                    .child(format!("Filter: {filter}")),
            );
        }
        let lines = self.output_display_lines();
        if lines.is_empty() {
            let message = if self.active_output_channel_is_empty() {
                "Output will appear here."
            } else {
                "No output matches the filter."
            };
            return body.child(div().class("panel-empty").child(message));
        }
        let line_class = if self.output_word_wrap {
            "output-line wrap"
        } else {
            "output-line"
        };
        for (idx, line) in lines.into_iter().enumerate() {
            body = body.child(
                div()
                    .id(format!("output-line-{idx}"))
                    .class(line_class)
                    .child(line),
            );
        }
        body
    }

    fn render_terminal_body(&mut self, cx: &mut Context<Self>) -> Div {
        // VS Code starts the terminal automatically when the Terminal panel is
        // focused — there is no "Start Terminal" button.
        if self.terminal.is_none() {
            self.ensure_terminal(cx);
        }
        if self.terminal.is_none() {
            return div()
                .id("panel-body")
                .class("panel-body panel-terminal")
                .child(div().class("terminal-starting").child("Starting terminal…"));
        }
        // Keep the PTY size in sync with the panel dimensions.
        let panel_w = self.geom.vp_w;
        let body_h = self.panel_h - PANEL_HEADER_H;
        let term_char_w = (self.char_w * TERM_FONT / FONT_SIZE).max(4.0);
        let cols = (((panel_w - 18.0) / term_char_w).floor() as i64)
            .clamp(20, 500) as usize;
        let rows = (((body_h - 12.0) / TERM_LINE_H).floor() as i64)
            .clamp(4, 200) as usize;
        let mut pty_resizes: Vec<(i64, u16, u16)> = Vec::new();
        if let Some(view) = self.terminal.as_mut() {
            if view.cols != cols || view.rows != rows {
                view.model.resize(rows, cols);
                view.cols = cols;
                view.rows = rows;
                if let Some(session) = &view.session {
                    session.resize(rows as u16, cols as u16);
                } else if let Some(id) = view.ext_pty_id {
                    pty_resizes.push((id, rows as u16, cols as u16));
                }
                let max_back = view.model.scrollback_len();
                view.scroll_back = view.scroll_back.min(max_back);
            }
        }
        for terminal in &mut self.task_terminals {
            let view = &mut terminal.view;
            if view.cols != cols || view.rows != rows {
                view.model.resize(rows, cols);
                view.cols = cols;
                view.rows = rows;
                if let Some(session) = &view.session {
                    session.resize(rows as u16, cols as u16);
                } else if let Some(id) = view.ext_pty_id {
                    pty_resizes.push((id, rows as u16, cols as u16));
                }
                let max_back = view.model.scrollback_len();
                view.scroll_back = view.scroll_back.min(max_back);
            }
        }
        for terminal in &mut self.ext_terminals {
            let view = &mut terminal.view;
            if view.cols != cols || view.rows != rows {
                view.model.resize(rows, cols);
                view.cols = cols;
                view.rows = rows;
                if let Some(session) = &view.session {
                    session.resize(rows as u16, cols as u16);
                } else if let Some(id) = view.ext_pty_id {
                    pty_resizes.push((id, rows as u16, cols as u16));
                }
                let max_back = view.model.scrollback_len();
                view.scroll_back = view.scroll_back.min(max_back);
            }
        }
        if !pty_resizes.is_empty() {
            if let Some(host) = &self.exthost {
                for (id, rows, cols) in pty_resizes {
                    host.terminal_pty_resize(id, rows, cols);
                }
            }
        }
        self.refresh_terminal_search();
        let Some(view) = self.terminal.as_ref() else {
            return div().id("panel-body").class("panel-body");
        };
        let scroll_back = view.scroll_back.min(view.model.scrollback_len());
        let visible = view.model.visible_row_refs(view.rows, scroll_back);
        let total = view.model.scrollback_len() + view.model.rows();
        let bottom = total.saturating_sub(scroll_back);
        let start = bottom.saturating_sub(visible.len());
        let (crow, ccol) = view.model.cursor();
        let cursor_combined = view.model.scrollback_len() + crow;
        let cursor_visible = view.exited.is_none() && scroll_back == 0;
        let cursor_display = cursor_combined.checked_sub(start).filter(|r| *r < visible.len());
        let selection = self.terminal_selection_range();
        let focused = self.focus == FocusArea::Terminal;
        let search_active = self.terminal_search.open && !self.terminal_search.query.is_empty();
        let search_matches: &[crate::model::terminal::TerminalSearchMatch] =
            if search_active {
                &self.terminal_search.matches
            } else {
                &[]
            };
        let visible_end = start + visible.len();
        let first_visible_match = if search_matches.is_empty() {
            0
        } else {
            search_matches.partition_point(|m| m.row < start)
        };
        let last_visible_match = if search_matches.is_empty() {
            0
        } else {
            search_matches.partition_point(|m| m.row < visible_end)
        };
        let active_match = if search_matches.is_empty() {
            None
        } else {
            Some(self.terminal_search.index.min(search_matches.len() - 1))
        };
        let mut next_match = first_visible_match;

        let mut terminal = div()
            .id("terminal")
            .class(if focused {
                "terminal focused"
            } else {
                "terminal"
            })
            .on_any_mouse_down(cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                this.focus = FocusArea::Terminal;
                this.terminal_search.open = false;
                cx.stop_propagation();
                let tracking = this
                    .terminal
                    .as_ref()
                    .map(|view| view.model.mouse_tracking())
                    .unwrap_or(false);
                if !tracking
                    && e.button == MouseButton::Left
                    && e.modifiers.control
                    && !e.modifiers.shift
                {
                    let uri = {
                        let Some(view) = this.terminal.as_ref() else {
                            return;
                        };
                        let Some(bounds) = window.bounds_of("terminal") else {
                            return;
                        };
                        let rel_x = e.position.x.0 - bounds.origin.x;
                        let rel_y = e.position.y.0 - bounds.origin.y;
                        let (row, col) = terminal_cell_at(view, rel_x, rel_y, term_char_w);
                        view.model.hyperlink_at(row, col).map(str::to_string)
                    };
                    if let Some(uri) = uri {
                        match super::extensions::open_external_uri(&uri) {
                            Ok(()) => this.status_message = Some(format!("Opened externally: {uri}")),
                            Err(err) => this.status_message = Some(format!("Failed to open URI: {err}")),
                        }
                        if let Some(view) = this.terminal.as_mut() {
                            view.menu_pos = None;
                        }
                        cx.notify();
                        return;
                    }
                }
                if tracking && !e.modifiers.shift {
                    if let Some((row, col)) =
                        this.terminal_mouse_cell_at(e.position, window, term_char_w)
                    {
                        let _ = this.terminal_mouse_report(TerminalMouseEvent::Press {
                            button: match e.button {
                                MouseButton::Left => 0,
                                MouseButton::Middle => 1,
                                MouseButton::Right => 2,
                            },
                            row,
                            col,
                            shift: e.modifiers.shift,
                            alt: e.modifiers.alt,
                            ctrl: e.modifiers.control,
                        });
                    }
                    if let Some(view) = this.terminal.as_mut() {
                        view.selection_anchor = None;
                        view.selection_head = None;
                    }
                    cx.notify();
                    return;
                }
                if e.button != MouseButton::Left {
                    if let Some(view) = this.terminal.as_mut() {
                        view.menu_pos = None;
                    }
                    cx.notify();
                    return;
                }
                let cell = {
                    let Some(view) = this.terminal.as_ref() else {
                        return;
                    };
                    let Some(bounds) = window.bounds_of("terminal") else {
                        return;
                    };
                    let rel_x = e.position.x.0 - bounds.origin.x;
                    let rel_y = e.position.y.0 - bounds.origin.y;
                    terminal_cell_at(view, rel_x, rel_y, term_char_w)
                };
                if let Some(view) = this.terminal.as_mut() {
                    view.menu_pos = None;
                    view.selecting = true;
                    view.selection_anchor = Some(cell);
                    view.selection_head = Some(cell);
                }
                cx.notify();
            }))
            .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, window, cx| {
                let tracking = this
                    .terminal
                    .as_ref()
                    .map(|view| view.model.mouse_tracking() && !e.modifiers.shift)
                    .unwrap_or(false);
                if tracking {
                    if let Some((row, col)) =
                        this.terminal_mouse_cell_at(e.position, window, term_char_w)
                    {
                        let button = e.pressed_button.map(|button| match button {
                            MouseButton::Left => 0,
                            MouseButton::Middle => 1,
                            MouseButton::Right => 2,
                        });
                        let _ = this.terminal_mouse_report(TerminalMouseEvent::Motion {
                            button,
                            row,
                            col,
                            shift: e.modifiers.shift,
                            alt: e.modifiers.alt,
                            ctrl: e.modifiers.control,
                        });
                    }
                    return;
                }
                if e.pressed_button != Some(MouseButton::Left) {
                    return;
                }
                let cell = {
                    let Some(view) = this.terminal.as_ref() else {
                        return;
                    };
                    if !view.selecting {
                        return;
                    }
                    let Some(bounds) = window.bounds_of("terminal") else {
                        return;
                    };
                    let rel_x = e.position.x.0 - bounds.origin.x;
                    let rel_y = e.position.y.0 - bounds.origin.y;
                    terminal_cell_at(view, rel_x, rel_y, term_char_w)
                };
                if let Some(view) = this.terminal.as_mut() {
                    view.selection_head = Some(cell);
                }
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseUpEvent, window, cx| {
                    let tracking = this
                        .terminal
                        .as_ref()
                        .map(|view| view.model.mouse_tracking() && !e.modifiers.shift)
                        .unwrap_or(false);
                    if tracking {
                        if let Some((row, col)) =
                            this.terminal_mouse_cell_at(e.position, window, term_char_w)
                        {
                            let _ = this.terminal_mouse_report(TerminalMouseEvent::Release {
                                button: 0,
                                row,
                                col,
                                shift: e.modifiers.shift,
                                alt: e.modifiers.alt,
                                ctrl: e.modifiers.control,
                            });
                        }
                    }
                    if let Some(view) = this.terminal.as_mut() {
                        view.selecting = false;
                    }
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(move |this, e: &MouseUpEvent, window, cx| {
                    let tracking = this
                        .terminal
                        .as_ref()
                        .map(|view| view.model.mouse_tracking() && !e.modifiers.shift)
                        .unwrap_or(false);
                    if tracking {
                        if let Some((row, col)) =
                            this.terminal_mouse_cell_at(e.position, window, term_char_w)
                        {
                            let _ = this.terminal_mouse_report(TerminalMouseEvent::Release {
                                button: 1,
                                row,
                                col,
                                shift: e.modifiers.shift,
                                alt: e.modifiers.alt,
                                ctrl: e.modifiers.control,
                            });
                        }
                    }
                    cx.notify();
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(move |this, e: &MouseUpEvent, window, cx| {
                    let tracking = this
                        .terminal
                        .as_ref()
                        .map(|view| view.model.mouse_tracking() && !e.modifiers.shift)
                        .unwrap_or(false);
                    if tracking {
                        if let Some((row, col)) =
                            this.terminal_mouse_cell_at(e.position, window, term_char_w)
                        {
                            let _ = this.terminal_mouse_report(TerminalMouseEvent::Release {
                                button: 2,
                                row,
                                col,
                                shift: e.modifiers.shift,
                                alt: e.modifiers.alt,
                                ctrl: e.modifiers.control,
                            });
                        }
                    }
                    cx.notify();
                }),
            )
            .on_context_menu(cx.listener(|this, e: &ContextMenuEvent, window, cx| {
                cx.stop_propagation();
                this.focus = FocusArea::Terminal;
                let suppress = this
                    .terminal
                    .as_ref()
                    .map(|view| view.model.mouse_tracking() && !e.modifiers.shift)
                    .unwrap_or(false);
                if suppress {
                    if let Some(view) = this.terminal.as_mut() {
                        view.menu_pos = None;
                    }
                    cx.notify();
                    return;
                }
                let pos = window.bounds_of("terminal").map(|bounds| {
                    (
                        e.position.x.0 - bounds.origin.x,
                        e.position.y.0 - bounds.origin.y,
                    )
                });
                if let Some(view) = this.terminal.as_mut() {
                    view.menu_pos = pos.or(Some((12.0, 12.0)));
                }
                cx.notify();
            }))
            .on_scroll_wheel(cx.listener(move |this, e: &ScrollWheelEvent, window, cx| {
                let tracking = this
                    .terminal
                    .as_ref()
                    .map(|view| view.model.mouse_tracking() && !e.modifiers.shift)
                    .unwrap_or(false);
                if tracking {
                    if let Some((row, col)) =
                        this.terminal_mouse_cell_at(e.position, window, term_char_w)
                    {
                        if e.delta.abs() > 0.0001 {
                            let _ = this.terminal_mouse_report(TerminalMouseEvent::Wheel {
                                up: e.delta > 0.0,
                                row,
                                col,
                                shift: e.modifiers.shift,
                                alt: e.modifiers.alt,
                                ctrl: e.modifiers.control,
                            });
                        }
                    }
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if let Some(view) = this.terminal.as_mut() {
                    let max_back = view.model.scrollback_len();
                    let delta = e.delta.round() as i32;
                    let cur = view.scroll_back as i32;
                    view.scroll_back = (cur + delta).clamp(0, max_back as i32) as usize;
                    view.menu_pos = None;
                }
                cx.stop_propagation();
                cx.notify();
            }));

        for (ri, row) in visible.iter().enumerate() {
            let mut row_el = div().class("term-row");
            let abs_row = start + ri;
            let selected_cols = selection.and_then(|(a, b)| {
                if abs_row < a.0 || abs_row > b.0 {
                    None
                } else {
                    Some((
                        if abs_row == a.0 { a.1 } else { 0 },
                        if abs_row == b.0 {
                            b.1
                        } else {
                            usize::MAX
                        },
                    ))
                }
            });
            while next_match < last_visible_match && search_matches[next_match].row < abs_row {
                next_match += 1;
            }
            let row_match_start = next_match;
            while next_match < last_visible_match && search_matches[next_match].row == abs_row {
                next_match += 1;
            }
            let row_matches = &search_matches[row_match_start..next_match];
            let mut row_match_pos = 0usize;
            // Group runs of cells with identical styling. The style signature
            // is compared structurally per cell; CSS class/color strings are
            // only allocated when a run actually starts.
            let mut run_text = String::new();
            let mut run_sig: Option<((String, Option<Rgba>, Option<Rgba>), TermStyleKey)> =
                None;
            let mut spans: Vec<Div> = Vec::new();
            let flush = |run_text: &mut String,
                             run_sig: &mut Option<(
                (String, Option<Rgba>, Option<Rgba>),
                TermStyleKey,
            )>,
                             spans: &mut Vec<Div>| {
                if run_text.is_empty() {
                    return;
                }
                if let Some(((class, fg, bg), _)) = run_sig.take() {
                    let mut sp = span().class(class).child(std::mem::take(run_text));
                    if let Some(fg) = fg {
                        sp = sp.text_color(fg);
                    }
                    if let Some(bg) = bg {
                        sp = sp.bg(bg);
                    }
                    spans.push(sp);
                }
            };
            for (ci, cell) in row.iter().enumerate() {
                let is_cursor = cursor_visible && cursor_display == Some(ri) && ci == ccol;
                let is_selected = selected_cols.is_some_and(|(a, b)| ci >= a && ci <= b);
                let mut search_kind = 0u8;
                while row_match_pos < row_matches.len() {
                    let m = &row_matches[row_match_pos];
                    if ci >= m.end_col {
                        row_match_pos += 1;
                        continue;
                    }
                    if ci >= m.start_col && ci < m.end_col {
                        search_kind = if Some(row_match_start + row_match_pos) == active_match {
                            2
                        } else {
                            1
                        };
                    }
                    break;
                }
                let key = term_style_key(cell, is_cursor, focused, is_selected, search_kind);
                if run_sig.as_ref().is_none_or(|(_, k)| *k != key) {
                    flush(&mut run_text, &mut run_sig, &mut spans);
                    let style =
                        cell_style(cell, is_cursor, focused, is_selected, search_kind);
                    run_sig = Some((style, key));
                }
                run_text.push(cell.ch);
            }
            flush(&mut run_text, &mut run_sig, &mut spans);
            for sp in spans {
                row_el = row_el.child(sp);
            }
            terminal = terminal.child(row_el);
        }
        if let Some(code) = view.exited {
            terminal = terminal.child(
                div()
                    .class("term-exited")
                    .child(format!("[process exited with code {code}]")),
            );
        }
        let menu_pos = view.menu_pos;
        let mut body = div()
            .id("panel-body")
            .class("panel-body panel-terminal");
        if !self.task_terminals.is_empty() || !self.ext_terminals.is_empty() {
            let primary_label = self
                .ext_terminal_name
                .clone()
                .or_else(|| self.task_label.clone())
                .or_else(|| self.terminal_profile_name.clone())
                .unwrap_or_else(|| self.terminal_shell_label());
            let mut tabs = div()
                .id("task-terminal-tabs")
                .class("task-terminal-tabs")
                .child(
                    div()
                        .id("task-terminal-tab-primary")
                        .class("task-terminal-tab active")
                        .child(primary_label),
                );
            for (index, terminal) in self.task_terminals.iter().enumerate() {
                let label = terminal.label.clone();
                tabs = tabs.child(
                    div()
                        .id(format!("task-terminal-tab-{index}"))
                        .class("task-terminal-tab")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.select_task_terminal(index);
                            cx.notify();
                        }))
                        .child(label),
                );
            }
            for terminal in &self.ext_terminals {
                let id = terminal.id.clone();
                let label = terminal.name.clone();
                let tab_id = format!("ext-terminal-tab-{id}");
                tabs = tabs.child(
                    div()
                        .id(tab_id)
                        .class("task-terminal-tab")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.ext_terminal_show(&id, false, cx);
                            cx.notify();
                        }))
                        .child(label),
                );
            }
            body = body.child(tabs);
        }
        if self.terminal_search.open {
            let query = self.terminal_search.query.clone();
            let match_count = self.terminal_search.matches.len();
            let active_match = if match_count == 0 {
                0
            } else {
                self.terminal_search.index.min(match_count - 1) + 1
            };
            let count_text = if query.is_empty() {
                String::new()
            } else if match_count == 0 {
                "No results".to_string()
            } else {
                format!("{active_match} of {match_count}")
            };
            let case_class = if self.terminal_search.case_sensitive {
                "find-toggle on"
            } else {
                "find-toggle"
            };
            let mut input = div()
                .id("terminal-find-input")
                .class("find-input focus")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.focus = FocusArea::Terminal;
                        cx.notify();
                    }),
                );
            if query.is_empty() {
                input = input.child(span().class("placeholder").child("Find"));
            } else {
                input = input.child(query);
            }
            let widget = div()
                .id("terminal-find-widget")
                .class("terminal-find")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.focus = FocusArea::Terminal;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .class("find-row")
                        .child(input)
                        .child(span().class("find-count").child(count_text))
                        .child(
                            div()
                                .id("terminal-find-case")
                                .class(case_class)
                                .title("Match Case")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_terminal_search_case();
                                        cx.notify();
                                    }),
                                )
                                .child("Aa"),
                        )
                        .child(
                            div()
                                .id("terminal-find-prev")
                                .class("find-btn")
                                .title("Previous Match")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.terminal_search_step(-1);
                                        cx.notify();
                                    }),
                                )
                                .child(icons::icon(icons::CHEVRON_UP)),
                        )
                        .child(
                            div()
                                .id("terminal-find-next")
                                .class("find-btn")
                                .title("Next Match")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.terminal_search_step(1);
                                        cx.notify();
                                    }),
                                )
                                .child(icons::icon(icons::CHEVRON_DOWN)),
                        )
                        .child(
                            div()
                                .id("terminal-find-close")
                                .class("find-btn")
                                .title("Close")
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.close_terminal_search();
                                        cx.notify();
                                    }),
                                )
                                .child(icons::icon(icons::CLOSE)),
                        ),
                );
            body = body.child(widget);
        }
        body = body.child(terminal);
        if let Some((mx, my)) = menu_pos {
            let menu_item = |id: &'static str, label: &'static str| {
                div()
                    .id(id)
                    .class("terminal-menu-item")
                    .child(label.to_string())
            };
            let menu = div()
                .id("terminal-menu")
                .class("terminal-menu")
                .left(px(mx))
                .top(px(my))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    menu_item("terminal-menu-copy", "Copy")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.terminal_copy_selection(window);
                            if let Some(view) = this.terminal.as_mut() {
                                view.menu_pos = None;
                            }
                            cx.notify();
                        })),
                )
                .child(
                    menu_item("terminal-menu-paste", "Paste")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.terminal_paste_clipboard(window);
                            cx.notify();
                        })),
                )
                .child(
                    menu_item("terminal-menu-find", "Find")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(view) = this.terminal.as_mut() {
                                view.menu_pos = None;
                            }
                            this.open_terminal_search(cx);
                        })),
                )
                .child(
                    menu_item("terminal-menu-select-all", "Select All")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.terminal_select_all();
                            cx.notify();
                        })),
                )
                .child(
                    menu_item("terminal-menu-clear", "Clear")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.terminal_clear();
                            cx.notify();
                        })),
                )
                .child(
                    menu_item("terminal-menu-restart", "Restart Terminal")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.restart_terminal(cx);
                            cx.notify();
                        })),
                );
            body = body.child(menu);
        }
        body
    }
}

fn terminal_visible_start(view: &TerminalView) -> usize {
    let total = view.model.scrollback_len() + view.model.rows();
    let max_back = total.saturating_sub(view.rows.max(1));
    let back = view.scroll_back.min(max_back);
    total.saturating_sub(back).saturating_sub(view.rows.max(1))
}

fn terminal_cell_at(
    view: &TerminalView,
    rel_x: f32,
    rel_y: f32,
    term_char_w: f32,
) -> (usize, usize) {
    let start = terminal_visible_start(view);
    let row = ((rel_y / TERM_LINE_H).floor().max(0.0) as usize)
        .min(view.rows.saturating_sub(1));
    let col = ((rel_x / term_char_w.max(1.0)).floor().max(0.0) as usize)
        .min(view.cols.saturating_sub(1));
    (start + row, col)
}

/// Class and optional inline colors for one terminal cell.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TermStyleKey {
    cursor: u8,
    selected: bool,
    search_kind: u8,
    fg: TermColor,
    bg: TermColor,
    flags: u8,
    link: bool,
}

fn term_style_key(
    cell: &Cell,
    is_cursor: bool,
    focused: bool,
    is_selected: bool,
    search_kind: u8,
) -> TermStyleKey {
    if is_cursor {
        return TermStyleKey {
            cursor: if focused { 1 } else { 2 },
            selected: false,
            search_kind: 0,
            fg: TermColor::Default,
            bg: TermColor::Default,
            flags: 0,
            link: false,
        };
    }
    let (fg, bg) = if cell.inverse {
        (cell.bg, cell.fg)
    } else {
        (cell.fg, cell.bg)
    };
    TermStyleKey {
        cursor: 0,
        selected: is_selected,
        search_kind,
        fg,
        bg,
        flags: (cell.bold as u8)
            | ((cell.italic as u8) << 1)
            | ((cell.underline as u8) << 2),
        link: cell.link != 0,
    }
}

fn cell_style(
    cell: &Cell,
    is_cursor: bool,
    focused: bool,
    is_selected: bool,
    search_kind: u8,
) -> (String, Option<Rgba>, Option<Rgba>) {
    if is_cursor {
        return (
            if focused {
                "term-cursor".to_string()
            } else {
                "term-cursor unfocused".to_string()
            },
            None,
            None,
        );
    }
    let mut classes: Vec<String> = Vec::new();
    if is_selected {
        classes.push("term-selected".to_string());
    }
    match search_kind {
        1 => classes.push("term-find-match".to_string()),
        2 => classes.push("term-find-current".to_string()),
        _ => {}
    }
    let (fg, bg) = if cell.inverse {
        (cell.bg, cell.fg)
    } else {
        (cell.fg, cell.bg)
    };
    let mut fg_css: Option<Rgba> = None;
    let mut bg_css: Option<Rgba> = None;
    match fg {
        TermColor::Default => {}
        TermColor::Indexed(i) if i < 16 => classes.push(format!("term-fg-{i}")),
        TermColor::Indexed(i) => {
            let (r, g, b) = ansi256_rgb(i);
            fg_css = Some(term_rgb(r, g, b));
        }
        TermColor::Rgb(r, g, b) => fg_css = Some(term_rgb(r, g, b)),
    }
    match bg {
        TermColor::Default => {}
        TermColor::Indexed(i) if i < 16 => classes.push(format!("term-bg-{i}")),
        TermColor::Indexed(i) => {
            let (r, g, b) = ansi256_rgb(i);
            bg_css = Some(term_rgb(r, g, b));
        }
        TermColor::Rgb(r, g, b) => bg_css = Some(term_rgb(r, g, b)),
    }
    if cell.bold {
        classes.push("term-bold".into());
    }
    if cell.italic {
        classes.push("term-italic".into());
    }
    if cell.underline {
        classes.push("term-underline".into());
    }
    if cell.link != 0 {
        classes.push("term-link".into());
    }
    (classes.join(" "), fg_css, bg_css)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_terminal_spec_handles_literal_path_and_configured_fallback() {
        let spec = extension_terminal_spec(
            Some(" /path/with spaces/sh "),
            vec!["-l".into()],
            Some("/bin/bash -i"),
            Some(PathBuf::from("/tmp")),
            vec![("KEY".into(), "VALUE".into())],
            10,
            40,
        );
        assert_eq!(spec.command, vec!["/path/with spaces/sh", "-l"]);
        assert_eq!(spec.cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(spec.env, vec![("KEY".to_string(), "VALUE".to_string())]);
        assert_eq!(spec.rows, 10);
        assert_eq!(spec.cols, 40);

        let spec = extension_terminal_spec(
            None,
            vec!["-i".into()],
            Some("/bin/bash -l"),
            None,
            Vec::new(),
            10,
            40,
        );
        assert_eq!(spec.command, vec!["/bin/bash", "-l", "-i"]);

        let spec = extension_terminal_spec(
            Some("   "),
            Vec::new(),
            Some("/bin/zsh -l"),
            None,
            Vec::new(),
            10,
            40,
        );
        assert_eq!(spec.command, vec!["/bin/zsh", "-l"]);
    }
}
