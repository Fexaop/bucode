//! Bottom panel: Problems (LSP diagnostics), Output (LSP/extension logs) and
//! the integrated Terminal (PTY-backed, rendered from `TerminalModel`).

use std::path::PathBuf;
use std::sync::Arc;

use blenderui::prelude::*;

use crate::model::document::{Position, char_col_from_utf16};
use crate::model::terminal::{Cell, TermColor, TerminalModel};
use crate::services::pty::{TerminalCallback, TerminalEvent, TerminalSession, TerminalSpec};

use super::{
    FONT_SIZE, FocusArea, PanelTab, TERM_FONT, TERM_LINE_H, TerminalView, Workbench,
};

const PANEL_HEADER_H: f32 = 30.0;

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

fn term_rgb(r: u8, g: u8, b: u8) -> Rgba {
    rgb(((r as u32) << 16) | ((g as u32) << 8) | b as u32)
}

impl Workbench {
    // ---- terminal lifecycle -------------------------------------------------

    pub(super) fn ensure_terminal(&mut self, cx: &mut Context<Self>) {
        if self
            .terminal
            .as_ref()
            .is_some_and(|t| t.exited.is_none() && t.session.is_some())
        {
            return;
        }
        let spec = TerminalSpec::shell(
            self.settings.terminal_shell.as_deref(),
            self.workspace.root.clone(),
            self.terminal_rows_hint(),
            self.terminal_cols_hint(),
        );
        self.start_terminal_spec(spec, cx);
    }

    pub(super) fn restart_terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(old) = self.terminal.take() {
            if let Some(session) = old.session {
                session.kill();
            }
        }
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
            rows: self.terminal_rows_hint(),
            cols: self.terminal_cols_hint(),
        };
        self.panel_visible = true;
        self.panel_tab = PanelTab::Terminal;
        self.focus = FocusArea::Terminal;
        self.start_terminal_spec(spec, cx);
    }

    /// Start (or switch to) an extension-created terminal described by
    /// `window.createTerminal`.
    pub(super) fn start_extension_terminal(
        &mut self,
        shell_path: Option<&str>,
        shell_args: &[String],
        cwd: Option<PathBuf>,
        env: Vec<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        let cwd = cwd.or_else(|| self.workspace.root.clone());
        let rows = self.terminal_rows_hint();
        let cols = self.terminal_cols_hint();
        let spec = match shell_path.map(str::trim).filter(|p| !p.is_empty()) {
            Some(path) => {
                let mut command = vec![path.to_string()];
                command.extend(shell_args.iter().cloned());
                TerminalSpec {
                    command,
                    cwd,
                    env,
                    rows,
                    cols,
                }
            }
            None => {
                let mut spec = TerminalSpec::shell(
                    self.settings.terminal_shell.as_deref(),
                    cwd,
                    rows,
                    cols,
                );
                spec.command.extend(shell_args.iter().cloned());
                spec.env = env;
                spec
            }
        };
        self.start_terminal_spec(spec, cx);
    }

    fn terminal_rows_hint(&self) -> u16 {
        (((self.panel_h - PANEL_HEADER_H - 12.0) / TERM_LINE_H).floor() as i64).clamp(4, 200) as u16
    }

    fn terminal_cols_hint(&self) -> u16 {
        let term_char_w = (self.char_w * TERM_FONT / FONT_SIZE).max(4.0);
        (((self.geom.vp_w - 18.0) / term_char_w).floor() as i64).clamp(20, 500) as u16
    }

    fn start_terminal_spec(&mut self, spec: TerminalSpec, cx: &mut Context<Self>) {
        if let Some(old) = self.terminal.take() {
            if let Some(session) = old.session {
                session.kill();
            }
        }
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
                    wb.on_terminal_event(generation, event);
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
                });
            }
        }
    }

    /// Start (or switch to) an extension pseudoterminal terminal. The
    /// terminal model is fed through `TerminalPtyWrite` events and keystrokes
    /// are forwarded through `terminal_pty_input` messages.
    pub(super) fn start_extension_pty_terminal(&mut self, id: i64, cx: &mut Context<Self>) {
        if let Some(old) = self.terminal.take() {
            if let Some(session) = old.session {
                session.kill();
            }
        }
        self.terminal_generation += 1;
        let generation = self.terminal_generation;
        let rows = self.terminal_rows_hint() as usize;
        let cols = self.terminal_cols_hint() as usize;
        let model = TerminalModel::new(rows, cols);
        self.terminal = Some(TerminalView {
            model,
            session: None,
            ext_pty_id: Some(id),
            rows,
            cols,
            generation,
            exited: None,
            scroll_back: 0,
            selection_anchor: None,
            selection_head: None,
            selecting: false,
            menu_pos: None,
        });
        if let Some(host) = &self.exthost {
            host.terminal_pty_open(id, rows as u16, cols as u16);
        }
        cx.notify();
    }

    /// Route input to the active terminal: a local PTY session or an
    /// extension-controlled pseudoterminal.
    pub(super) fn send_terminal_input(&mut self, data: &str) {
        let mut session = None;
        let mut pty_id = None;
        if let Some(view) = self.terminal.as_mut() {
            view.scroll_back = 0;
            if let Some(active) = &view.session {
                session = Some(active.clone());
            } else {
                pty_id = view.ext_pty_id;
            }
        }
        if let Some(session) = session {
            session.write(data.as_bytes());
        } else if let Some(id) = pty_id {
            if let Some(host) = &self.exthost {
                host.terminal_pty_input(id, data);
            }
        }
    }

    pub(super) fn send_terminal_input_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let session = self
            .terminal
            .as_mut()
            .and_then(|view| {
                view.scroll_back = 0;
                view.session.clone()
            });
        if let Some(session) = session {
            session.write(bytes);
        } else {
            let text = String::from_utf8_lossy(bytes).into_owned();
            self.send_terminal_input(&text);
        }
    }

    pub(super) fn on_terminal_event(&mut self, generation: u64, event: TerminalEvent) {
        let Some(view) = self.terminal.as_mut() else {
            return;
        };
        if view.generation != generation {
            return;
        }
        match event {
            TerminalEvent::Output(bytes) => {
                view.model.feed(&bytes);
                let replies = view.model.take_responses();
                if !replies.is_empty() {
                    if let Some(session) = &view.session {
                        session.write(&replies);
                    }
                }
                let max = view.model.scrollback_len();
                view.scroll_back = view.scroll_back.min(max);
            }
            TerminalEvent::Exited(code) => {
                view.exited = Some(code.unwrap_or(-1));
                view.session = None;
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
                self.send_terminal_input(&payload);
                if let Some(view) = self.terminal.as_mut() {
                    view.selection_anchor = None;
                    view.selection_head = None;
                    view.menu_pos = None;
                }
                return true;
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
    }

    fn terminal_kill(&mut self) {
        let mut pty_id = None;
        if let Some(view) = self.terminal.as_mut() {
            if let Some(session) = view.session.take() {
                session.kill();
            }
            pty_id = view.ext_pty_id;
            view.exited = Some(0);
            view.selection_anchor = None;
            view.selection_head = None;
            view.menu_pos = None;
        }
        if let Some(id) = pty_id {
            if let Some(host) = &self.exthost {
                host.terminal_pty_close(id);
            }
            self.ext_terminals.remove(&id);
            if self.ext_terminal_active == Some(id) {
                self.ext_terminal_active = None;
            }
        }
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
            self.send_terminal_input_bytes(&bytes);
        }
        cx.notify();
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
        let total_diags: usize = self.diagnostics.values().map(|v| v.len()).sum();
        let tab_btn = |id: &'static str, tab: PanelTab, label: String, cx: &mut Context<Self>| {
            let active = self.panel_tab == tab;
            let class = if active {
                "panel-tab active"
            } else {
                "panel-tab"
            };
            div()
                .id(id)
                .class(class)
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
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
                )
                .child(label)
        };

        let mut header = div()
            .class("panel-header")
            .child(tab_btn(
                "panel-tab-problems",
                PanelTab::Problems,
                format!("Problems {total_diags}"),
                cx,
            ))
            .child(tab_btn(
                "panel-tab-output",
                PanelTab::Output,
                "Output".to_string(),
                cx,
            ))
            .child(tab_btn(
                "panel-tab-chat",
                PanelTab::Chat,
                "Chat".to_string(),
                cx,
            ));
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
        header = header
            .child(tab_btn(
                "panel-tab-terminal",
                PanelTab::Terminal,
                format!(">_ {}", self.terminal_shell_label()),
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
                            this.debug.output.clear();
                            this.debug.console_input.clear();
                            cx.notify();
                        }),
                    )
                    .child("⌫"),
            );
        }
        if self.panel_tab == PanelTab::Terminal {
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
                    .child("+"),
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
                    .child("◫"),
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
                    .child("⌫"),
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
                                this.terminal_kill();
                                cx.notify();
                            }),
                        )
                        .child("🗑"),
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
                    .child("↻"),
            );
            let maximized = self.panel_h >= self.geom.win_h * 0.45;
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
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if this.panel_h >= this.geom.win_h * 0.45 {
                                this.panel_h = this
                                    .panel_h_restore
                                    .clamp(100.0, this.geom.win_h - 180.0);
                            } else {
                                this.panel_h_restore = this.panel_h;
                                this.panel_h = (this.geom.win_h - 140.0).max(220.0);
                            }
                            this.schedule_session_save();
                            cx.notify();
                        }),
                    )
                    .child(if maximized { "⌄" } else { "⌃" }),
            );
        }
        header = header.child(
            div()
                .id("panel-close")
                .class("panel-action")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.panel_visible = false;
                        if matches!(this.focus, FocusArea::Terminal | FocusArea::DebugConsole | FocusArea::Chat) {
                            this.focus = FocusArea::Editor;
                        }
                        cx.notify();
                    }),
                )
                .child("×"),
        );

        let body = match self.panel_tab {
            PanelTab::Problems => self.render_problems_body(cx),
            PanelTab::Output => self.render_output_body(cx),
            PanelTab::DebugConsole => self.render_debug_console_body(cx),
            PanelTab::Terminal => self.render_terminal_body(cx),
            PanelTab::Chat => self.render_chat_body(cx),
        };
        div()
            .class("panel")
            .h(px(self.panel_h))
            .child(header)
            .child(body)
    }

    fn render_problems_body(&mut self, cx: &mut Context<Self>) -> Div {
        let mut items: Vec<(PathBuf, crate::services::lsp::Diagnostic)> = Vec::new();
        for (path, list) in &self.diagnostics {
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
                1 => "⊗",
                2 => "⚠",
                3 => "ℹ",
                _ => "·",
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
                            this.load_file(&target);
                            if let Some(idx) = this.active {
                                let line = line.min(this.docs[idx].doc.line_count().saturating_sub(1));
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
                            cx.notify();
                        }),
                    )
                    .child(span().class(format!("problem-icon sev-{sev}")).child(icon))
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
        div()
            .id("panel-body")
            .class("panel-body panel-output panel-debug-console debug-console")
            .child(lines)
            .child(row)
    }

    fn render_output_body(&self, _cx: &mut Context<Self>) -> Div {
        let mut body = div().id("panel-body").class("panel-body panel-output");
        if self.lsp_output.is_empty() {
            return body.child(div().class("panel-empty").child("Output will appear here."));
        }
        let skip = self.lsp_output.len().saturating_sub(400);
        for line in &self.lsp_output[skip..] {
            body = body.child(div().class("output-line").child(line.clone()));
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
        let mut pty_resize = None;
        if let Some(view) = self.terminal.as_mut() {
            if view.cols != cols || view.rows != rows {
                view.model.resize(rows, cols);
                view.cols = cols;
                view.rows = rows;
                if let Some(session) = &view.session {
                    session.resize(rows as u16, cols as u16);
                } else if let Some(id) = view.ext_pty_id {
                    pty_resize = Some((id, rows as u16, cols as u16));
                }
                let max_back = view.model.scrollback_len();
                view.scroll_back = view.scroll_back.min(max_back);
            }
        }
        if let Some((id, rows, cols)) = pty_resize {
            if let Some(host) = &self.exthost {
                host.terminal_pty_resize(id, rows, cols);
            }
        }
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

        let mut terminal = div()
            .id("terminal")
            .class(if focused {
                "terminal focused"
            } else {
                "terminal"
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    this.focus = FocusArea::Terminal;
                    cx.stop_propagation();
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
                }),
            )
            .on_mouse_move(cx.listener(move |this, e: &MouseMoveEvent, window, cx| {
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
                cx.listener(|this, _, _, cx| {
                    if let Some(view) = this.terminal.as_mut() {
                        view.selecting = false;
                    }
                    cx.notify();
                }),
            )
            .on_context_menu(cx.listener(|this, e: &ContextMenuEvent, window, cx| {
                cx.stop_propagation();
                this.focus = FocusArea::Terminal;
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
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, cx| {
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
                let key = term_style_key(cell, is_cursor, focused, is_selected);
                if run_sig.as_ref().is_none_or(|(_, k)| *k != key) {
                    flush(&mut run_text, &mut run_sig, &mut spans);
                    let style = cell_style(cell, is_cursor, focused, is_selected);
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
            .class("panel-body panel-terminal")
            .child(terminal);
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
    fg: TermColor,
    bg: TermColor,
    flags: u8,
}

fn term_style_key(
    cell: &Cell,
    is_cursor: bool,
    focused: bool,
    is_selected: bool,
) -> TermStyleKey {
    if is_cursor {
        return TermStyleKey {
            cursor: if focused { 1 } else { 2 },
            selected: false,
            fg: TermColor::Default,
            bg: TermColor::Default,
            flags: 0,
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
        fg,
        bg,
        flags: (cell.bold as u8)
            | ((cell.italic as u8) << 1)
            | ((cell.underline as u8) << 2),
    }
}

fn cell_style(
    cell: &Cell,
    is_cursor: bool,
    focused: bool,
    is_selected: bool,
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
    (classes.join(" "), fg_css, bg_css)
}
