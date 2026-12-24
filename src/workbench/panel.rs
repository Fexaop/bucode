//! Bottom panel: Problems (LSP diagnostics), Output (LSP/extension logs) and
//! the integrated Terminal (PTY-backed, rendered from `TerminalModel`).

use std::path::PathBuf;
use std::sync::Arc;

use blenderui::prelude::*;

use crate::model::document::{Position, char_col_from_utf16};
use crate::model::terminal::{Cell, TermColor, TerminalModel};
use crate::services::pty::{TerminalCallback, TerminalEvent, TerminalSession, TerminalSpec};

use super::{
    FONT_SIZE, FocusArea, PANEL_H, PanelTab, TERM_FONT, TERM_LINE_H, TerminalView, Workbench,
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

fn hex(r: u8, g: u8, b: u8) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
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

    fn terminal_rows_hint(&self) -> u16 {
        (((PANEL_H - PANEL_HEADER_H - 12.0) / TERM_LINE_H).floor() as i64).clamp(4, 200) as u16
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
                    rows,
                    cols,
                    generation,
                    exited: None,
                    scroll_back: 0,
                });
            }
            Err(e) => {
                self.status_message = Some(format!("Terminal failed: {e}"));
                self.terminal = Some(TerminalView {
                    model,
                    session: None,
                    rows,
                    cols,
                    generation,
                    exited: Some(-1),
                    scroll_back: 0,
                });
            }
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
                let max = view.model.scrollback_len();
                view.scroll_back = view.scroll_back.min(max);
            }
            TerminalEvent::Exited(code) => {
                view.exited = Some(code.unwrap_or(-1));
                view.session = None;
            }
        }
    }

    // ---- terminal input -----------------------------------------------------

    pub(super) fn terminal_key(
        &mut self,
        e: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers.clone();
        let bytes: Option<Vec<u8>> = match key {
            "Return" | "KP_Enter" => Some(b"\r".to_vec()),
            "BackSpace" => Some(vec![0x7f]),
            "Tab" => Some(b"\t".to_vec()),
            "Escape" => Some(vec![0x1b]),
            "Up" => Some(b"\x1b[A".to_vec()),
            "Down" => Some(b"\x1b[B".to_vec()),
            "Right" => Some(b"\x1b[C".to_vec()),
            "Left" => Some(b"\x1b[D".to_vec()),
            "Home" => Some(b"\x1b[H".to_vec()),
            "End" => Some(b"\x1b[F".to_vec()),
            "Prior" | "Page_Up" => Some(b"\x1b[5~".to_vec()),
            "Next" | "Page_Down" => Some(b"\x1b[6~".to_vec()),
            "Delete" => Some(b"\x1b[3~".to_vec()),
            "space" if !mods.control && !mods.alt => Some(vec![b' ']),
            _ => {
                if mods.control && !mods.alt {
                    let lower = key.to_ascii_lowercase();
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
                } else if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            if mods.alt {
                                let mut v = vec![0x1b];
                                v.extend_from_slice(ch.as_bytes());
                                Some(v)
                            } else {
                                Some(ch.as_bytes().to_vec())
                            }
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
            if let Some(view) = self.terminal.as_mut() {
                if let Some(session) = &view.session {
                    session.write(&bytes);
                }
                view.scroll_back = 0;
            }
        }
        cx.notify();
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
                            _ => {
                                if this.focus == FocusArea::Terminal {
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
                "panel-tab-terminal",
                PanelTab::Terminal,
                "Terminal".to_string(),
                cx,
            ))
            .child(div().class("panel-spacer"));
        if self.panel_tab == PanelTab::Terminal && self.terminal.is_some() {
            header = header.child(
                div()
                    .id("panel-terminal-restart")
                    .class("panel-action")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.restart_terminal(cx);
                            this.focus = FocusArea::Terminal;
                            cx.notify();
                        }),
                    )
                    .child("Restart"),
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
                        if this.focus == FocusArea::Terminal {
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
            PanelTab::Terminal => self.render_terminal_body(cx),
        };
        div().class("panel").child(header).child(body)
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
        let Some(_) = self.terminal.as_ref() else {
            return div().id("panel-body").class("panel-body").child(
                div()
                    .class("panel-empty")
                    .child(
                        div()
                            .id("terminal-start")
                            .class("btn")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ensure_terminal(cx);
                                this.focus = FocusArea::Terminal;
                                cx.notify();
                            }))
                            .child("Start Terminal"),
                    ),
            );
        };
        // Keep the PTY size in sync with the panel dimensions.
        let panel_w = self.geom.vp_w;
        let body_h = PANEL_H - PANEL_HEADER_H;
        let term_char_w = (self.char_w * TERM_FONT / FONT_SIZE).max(4.0);
        let cols = (((panel_w - 18.0) / term_char_w).floor() as i64)
            .clamp(20, 500) as usize;
        let rows = (((body_h - 12.0) / TERM_LINE_H).floor() as i64)
            .clamp(4, 200) as usize;
        if let Some(view) = self.terminal.as_mut() {
            if view.cols != cols || view.rows != rows {
                view.model.resize(rows, cols);
                view.cols = cols;
                view.rows = rows;
                if let Some(session) = &view.session {
                    session.resize(rows as u16, cols as u16);
                }
                let max_back = view.model.scrollback_len();
                view.scroll_back = view.scroll_back.min(max_back);
            }
        }
        let Some(view) = self.terminal.as_ref() else {
            return div().id("panel-body").class("panel-body");
        };
        let scroll_back = view.scroll_back.min(view.model.scrollback_len());
        let visible = view.model.visible_rows(view.rows, scroll_back);
        let total = view.model.scrollback_len() + view.model.rows();
        let bottom = total.saturating_sub(scroll_back);
        let start = bottom.saturating_sub(visible.len());
        let (crow, ccol) = view.model.cursor();
        let cursor_combined = view.model.scrollback_len() + crow;
        let cursor_visible = view.exited.is_none() && scroll_back == 0;
        let cursor_display = cursor_combined.checked_sub(start).filter(|r| *r < visible.len());

        let mut terminal = div()
            .id("terminal")
            .class("terminal")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.focus = FocusArea::Terminal;
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, _, cx| {
                if let Some(view) = this.terminal.as_mut() {
                    let max_back = view.model.scrollback_len();
                    let delta = e.delta.round() as i32;
                    let cur = view.scroll_back as i32;
                    view.scroll_back = (cur + delta).clamp(0, max_back as i32) as usize;
                }
                cx.stop_propagation();
                cx.notify();
            }));

        for (ri, row) in visible.iter().enumerate() {
            let mut row_el = div().class("term-row");
            // Group runs of cells with identical styling.
            let mut run_text = String::new();
            let mut run_sig: Option<(String, Option<String>, Option<String>)> = None;
            let mut spans: Vec<Div> = Vec::new();
            let flush = |run_text: &mut String,
                             run_sig: &mut Option<(String, Option<String>, Option<String>)>,
                             spans: &mut Vec<Div>| {
                if run_text.is_empty() {
                    return;
                }
                if let Some((class, fg, bg)) = run_sig.take() {
                    let mut sp = span().class(class).child(std::mem::take(run_text));
                    if let Some(fg) = fg {
                        sp = sp.css("color", fg);
                    }
                    if let Some(bg) = bg {
                        sp = sp.css("background", bg);
                    }
                    spans.push(sp);
                }
            };
            for (ci, cell) in row.iter().enumerate() {
                let is_cursor = cursor_visible
                    && cursor_display == Some(ri)
                    && ci == ccol;
                let sig = cell_style(cell, is_cursor);
                if run_sig.as_ref() != Some(&sig) {
                    flush(&mut run_text, &mut run_sig, &mut spans);
                    run_sig = Some(sig);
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
        div().id("panel-body").class("panel-body panel-terminal").child(terminal)
    }
}

/// Class and optional inline colors for one terminal cell.
fn cell_style(cell: &Cell, is_cursor: bool) -> (String, Option<String>, Option<String>) {
    if is_cursor {
        return ("term-cursor".to_string(), None, None);
    }
    let mut classes: Vec<String> = Vec::new();
    let (fg, bg) = if cell.inverse {
        (cell.bg, cell.fg)
    } else {
        (cell.fg, cell.bg)
    };
    let mut fg_css: Option<String> = None;
    let mut bg_css: Option<String> = None;
    match fg {
        TermColor::Default => {}
        TermColor::Indexed(i) if i < 16 => classes.push(format!("term-fg-{i}")),
        TermColor::Indexed(i) => {
            let (r, g, b) = ansi256_rgb(i);
            fg_css = Some(hex(r, g, b));
        }
        TermColor::Rgb(r, g, b) => fg_css = Some(hex(r, g, b)),
    }
    match bg {
        TermColor::Default => {}
        TermColor::Indexed(i) if i < 16 => classes.push(format!("term-bg-{i}")),
        TermColor::Indexed(i) => {
            let (r, g, b) = ansi256_rgb(i);
            bg_css = Some(hex(r, g, b));
        }
        TermColor::Rgb(r, g, b) => bg_css = Some(hex(r, g, b)),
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
