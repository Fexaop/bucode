//! Command palette, quick open, input prompts and confirmation dialogs.

use blenderui::prelude::*;

use std::borrow::Cow;
use std::path::Path;

use crate::model::commands::COMMANDS;
use crate::model::fuzzy::{FuzzyMatcher, highlight_runs};
use crate::model::settings::Theme;

use super::{
    ConfirmAction, ConfirmState, FocusArea, InputState, Overlay, PaletteItem, PaletteMode,
    PalettePayload, PaletteState, Workbench,
};

const PALETTE_ROWS: usize = 12;
const MAX_FILE_ITEMS: usize = 200;

fn relative_path_cow<'a>(path: &'a Path, root: Option<&Path>) -> Cow<'a, str> {
    let rel = root
        .and_then(|r| path.strip_prefix(r).ok())
        .unwrap_or(path);
    rel.to_string_lossy()
}

impl Workbench {
    pub(crate) fn open_palette(&mut self, mode: PaletteMode) {
        self.clear_theme_preview();
        let items = self.build_palette_items(mode, "");
        self.overlay = Overlay::Palette(PaletteState {
            mode,
            query: String::new(),
            selected: 0,
            items,
        });
        self.focus = FocusArea::Palette;
    }

    fn preview_palette_row(&mut self, idx: usize) {
        let payload = match &self.overlay {
            Overlay::Palette(state) => state.items.get(idx).map(|item| item.payload.clone()),
            _ => None,
        };
        if let Some(payload) = payload {
            self.preview_palette_payload(&payload);
        }
    }

    fn build_palette_items(&self, mode: PaletteMode, query: &str) -> Vec<PaletteItem> {
        let mut scored: Vec<(i64, PaletteItem)> = Vec::new();
        let mut palette_matcher = (!query.is_empty()).then(|| FuzzyMatcher::new(query));
        match mode {
            PaletteMode::Command => {
                for cmd in COMMANDS {
                    let label = cmd.palette_label();
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label,
                                detail: cmd.keybinding.unwrap_or("").to_string(),
                                positions: Vec::new(),
                                payload: PalettePayload::Command(cmd.id),
                            },
                        ));
                    } else if let Some(m) = palette_matcher
                        .as_mut()
                        .and_then(|matcher| matcher.match_candidate(&label))
                    {
                        scored.push((
                            // Prefer built-in commands over extension commands on
                            // an otherwise equal match (e.g. "Format Document").
                            m.score + 1000,
                            PaletteItem {
                                label,
                                detail: cmd.keybinding.unwrap_or("").to_string(),
                                positions: m.positions,
                                payload: PalettePayload::Command(cmd.id),
                            },
                        ));
                    }
                }
                for cmd in &self.ext_commands {
                    if cmd.command.is_empty() || cmd.title.is_empty() {
                        continue;
                    }
                    let label = match &cmd.category {
                        Some(cat) if !cat.is_empty() => format!("{}: {}", cat, cmd.title),
                        _ => cmd.title.clone(),
                    };
                    let payload = PalettePayload::ExtensionCommand(cmd.command.clone());
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label,
                                detail: "extension".to_string(),
                                positions: Vec::new(),
                                payload,
                            },
                        ));
                    } else if let Some(m) = palette_matcher
                        .as_mut()
                        .and_then(|matcher| matcher.match_candidate(&label))
                    {
                        scored.push((
                            m.score,
                            PaletteItem {
                                label,
                                detail: "extension".to_string(),
                                positions: m.positions,
                                payload,
                            },
                        ));
                    }
                }
            }
            PaletteMode::Symbols => {
                for sym in &self.symbols {
                    let label = format!("{} {}", sym.name, sym.detail);
                    let label = label.trim().to_string();
                    let detail = crate::services::lsp::symbol_kind_label(sym.kind).to_string();
                    let payload = PalettePayload::Location {
                        path: sym.path.clone(),
                        line: sym.selection.start.line as usize,
                        utf16_col: sym.selection.start.character,
                    };
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label,
                                detail,
                                positions: Vec::new(),
                                payload,
                            },
                        ));
                    } else if let Some(m) = palette_matcher
                        .as_mut()
                        .and_then(|matcher| matcher.match_candidate(&label))
                    {
                        scored.push((
                            m.score,
                            PaletteItem {
                                label,
                                detail,
                                positions: m.positions,
                                payload,
                            },
                        ));
                    }
                }
            }
            PaletteMode::ColorTheme => {
                for theme in self.color_theme_list() {
                    let label = theme.label.clone();
                    let detail = if theme.id == self.active_color_theme.id {
                        "Active".to_string()
                    } else {
                        String::new()
                    };
                    let payload = match theme.id.as_str() {
                        "dark-modern" => PalettePayload::Theme(Theme::Dark),
                        "light-modern" => PalettePayload::Theme(Theme::Light),
                        "high-contrast" => PalettePayload::Theme(Theme::HighContrast),
                        _ => PalettePayload::NamedColorTheme(theme.id.clone()),
                    };
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label,
                                detail,
                                positions: Vec::new(),
                                payload,
                            },
                        ));
                    } else if let Some(m) = palette_matcher
                        .as_mut()
                        .and_then(|matcher| matcher.match_candidate(&label))
                    {
                        scored.push((
                            m.score,
                            PaletteItem {
                                label,
                                detail,
                                positions: m.positions,
                                payload,
                            },
                        ));
                    }
                }
            }
            PaletteMode::IconTheme => {
                for theme in self.icon_theme_list() {
                    let label = theme.label.clone();
                    let detail = if theme.id == self.active_icon_theme.id {
                        "Active".to_string()
                    } else {
                        String::new()
                    };
                    let payload = PalettePayload::IconTheme(theme.id.clone());
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label,
                                detail,
                                positions: Vec::new(),
                                payload,
                            },
                        ));
                    } else if let Some(m) = palette_matcher
                        .as_mut()
                        .and_then(|matcher| matcher.match_candidate(&label))
                    {
                        scored.push((
                            m.score,
                            PaletteItem {
                                label,
                                detail,
                                positions: m.positions,
                                payload,
                            },
                        ));
                    }
                }
            }
            PaletteMode::Branches => {
                let current = self.git_status.branch.clone();
                for branch in &self.git_branches {
                    let label = branch.clone();
                    let detail = if current.as_deref() == Some(branch.as_str()) {
                        "Current".to_string()
                    } else {
                        String::new()
                    };
                    let payload = PalettePayload::Branch(branch.clone());
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label,
                                detail,
                                positions: Vec::new(),
                                payload,
                            },
                        ));
                    } else if let Some(m) = palette_matcher
                        .as_mut()
                        .and_then(|matcher| matcher.match_candidate(&label))
                    {
                        scored.push((
                            m.score,
                            PaletteItem {
                                label,
                                detail,
                                positions: m.positions,
                                payload,
                            },
                        ));
                    }
                }
            }
            PaletteMode::References => {
                let root = self.workspace.root.clone();
                for loc in &self.references {
                    let rel = match &root {
                        Some(r) => loc
                            .path
                            .strip_prefix(r)
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|_| loc.path.display().to_string()),
                        None => loc.path.display().to_string(),
                    };
                    let line = loc.range.start.line as usize;
                    let label = format!(
                        "{rel}:{}:{}",
                        line + 1,
                        loc.range.start.character as usize + 1
                    );
                    let detail = self.line_preview(&loc.path, line);
                    let payload = PalettePayload::Location {
                        path: loc.path.clone(),
                        line,
                        utf16_col: loc.range.start.character,
                    };
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label,
                                detail,
                                positions: Vec::new(),
                                payload,
                            },
                        ));
                    } else if let Some(m) = palette_matcher
                        .as_mut()
                        .and_then(|matcher| matcher.match_candidate(&label))
                    {
                        scored.push((
                            m.score,
                            PaletteItem {
                                label,
                                detail,
                                positions: m.positions,
                                payload,
                            },
                        ));
                    }
                }
            }
            PaletteMode::CodeActions => {
                for (idx, action) in self.code_actions.iter().enumerate() {
                    let label = action.title.clone();
                    let mut detail = action.kind.clone().unwrap_or_default();
                    if action.is_preferred {
                        if !detail.is_empty() {
                            detail.push_str(" · ");
                        }
                        detail.push_str("preferred");
                    }
                    let payload = PalettePayload::CodeAction(idx);
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label,
                                detail,
                                positions: Vec::new(),
                                payload,
                            },
                        ));
                    } else if let Some(m) = palette_matcher
                        .as_mut()
                        .and_then(|matcher| matcher.match_candidate(&label))
                    {
                        scored.push((
                            m.score,
                            PaletteItem {
                                label,
                                detail,
                                positions: m.positions,
                                payload,
                            },
                        ));
                    }
                }
            }
            PaletteMode::DebugConfigs => {
                for (idx, config) in self.debug.configs.iter().enumerate() {
                    let label = config.name.clone();
                    let detail = format!("{} · {}", config.kind, config.request);
                    let payload = PalettePayload::DebugConfig(idx);
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label,
                                detail,
                                positions: Vec::new(),
                                payload,
                            },
                        ));
                    } else if let Some(m) = palette_matcher
                        .as_mut()
                        .and_then(|matcher| matcher.match_candidate(&label))
                    {
                        scored.push((
                            m.score,
                            PaletteItem {
                                label,
                                detail,
                                positions: m.positions,
                                payload,
                            },
                        ));
                    }
                }
            }
            PaletteMode::QuickOpen => {
                let root = self.workspace.root.as_deref();
                if query.is_empty() {
                    for path in self.workspace.file_index.iter().take(MAX_FILE_ITEMS) {
                        scored.push((
                            0,
                            PaletteItem {
                                label: relative_path_cow(path, root).into_owned(),
                                detail: String::new(),
                                positions: Vec::new(),
                                payload: PalettePayload::File(path.clone()),
                            },
                        ));
                    }
                } else {
                    // Score every path first without allocating labels or
                    // match-position vectors; only materialize the top hits.
                    let mut matcher = FuzzyMatcher::new(query);
                    let mut matches: Vec<(i64, usize)> = Vec::new();
                    for (idx, path) in self.workspace.file_index.iter().enumerate() {
                        if let Some(score) = matcher.score(&relative_path_cow(path, root)) {
                            matches.push((score, idx));
                        }
                    }
                    matches.sort_by(|a, b| b.0.cmp(&a.0));
                    for (score, idx) in matches.into_iter().take(MAX_FILE_ITEMS) {
                        let path = &self.workspace.file_index[idx];
                        let positions = matcher
                            .match_candidate(&relative_path_cow(path, root))
                            .map(|m| m.positions)
                            .unwrap_or_default();
                        scored.push((
                            score,
                            PaletteItem {
                                label: relative_path_cow(path, root).into_owned(),
                                detail: String::new(),
                                positions,
                                payload: PalettePayload::File(path.clone()),
                            },
                        ));
                    }
                }
            }
        }
        if !query.is_empty() {
            scored.sort_by(|a, b| b.0.cmp(&a.0));
        }
        scored
            .into_iter()
            .take(MAX_FILE_ITEMS)
            .map(|(_, item)| item)
            .collect()
    }

    fn line_preview(&self, path: &std::path::Path, line: usize) -> String {
        let key = Self::diag_key(path);
        if let Some(open) = self
            .docs
            .iter()
            .find(|o| o.doc.path.as_ref().is_some_and(|p| Self::diag_key(p) == key))
        {
            if line < open.doc.line_count() {
                return open.doc.line(line).trim().to_string();
            }
        }
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Some(l) = text.split('\n').nth(line) {
                return l.trim().to_string();
            }
        }
        String::new()
    }

    fn rebuild_palette(&mut self, query: &str) {
        let Overlay::Palette(state) = &mut self.overlay else {
            return;
        };
        state.query = query.to_string();
        state.selected = 0;
        let mode = state.mode;
        let items = self.build_palette_items(mode, query);
        if let Overlay::Palette(state) = &mut self.overlay {
            state.items = items;
        }
    }

    fn accept_palette_item(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Overlay::Palette(state) = std::mem::replace(&mut self.overlay, Overlay::None) else {
            return;
        };
        self.clear_theme_preview();
        self.focus = FocusArea::Editor;
        if let Some(item) = state.items.get(idx) {
            match item.payload.clone() {
                PalettePayload::Command(id) => {
                    self.execute_command(id, window, cx);
                    return;
                }
                PalettePayload::File(path) => {
                    self.load_file(&path);
                }
                PalettePayload::Branch(branch) => {
                    self.run_git_action(super::git::GitAction::Checkout(branch), cx);
                    return;
                }
                PalettePayload::Theme(theme) => {
                    self.select_color_theme(theme.name());
                }
                PalettePayload::NamedColorTheme(name) => {
                    self.select_color_theme(&name);
                }
                PalettePayload::IconTheme(name) => {
                    self.select_icon_theme(&name);
                }
                PalettePayload::ExtensionCommand(command) => {
                    self.run_extension_command(&command, cx);
                    return;
                }
                PalettePayload::CodeAction(idx) => {
                    self.apply_code_action(idx, cx);
                    return;
                }
                PalettePayload::DebugConfig(idx) => {
                    if idx < self.debug.configs.len() {
                        self.debug.selected = idx;
                        let name = self.debug.configs[idx].name.clone();
                        self.status_message = Some(format!("Selected configuration: {name}"));
                    }
                }
                PalettePayload::Location {
                    path,
                    line,
                    utf16_col,
                } => {
                    self.load_file(&path);
                    if let Some(idx) = self.active {
                        let line_count = self.docs[idx].doc.line_count();
                        let line = line.min(line_count.saturating_sub(1));
                        let line_text = self.docs[idx].doc.line(line).into_owned();
                        let col = crate::model::document::char_col_from_utf16(&line_text, utf16_col);
                        self.docs[idx]
                            .doc
                            .set_cursor(crate::model::document::Position::new(line, col), false);
                        self.docs[idx].scroll_y =
                            (line as f32 * super::LINE_H - 80.0).max(0.0);
                        self.clamp_scroll();
                        self.ensure_cursor_visible();
                        self.focus = FocusArea::Editor;
                    }
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn palette_key(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        match key {
            "Escape" => {
                self.overlay = Overlay::None;
                self.clear_theme_preview();
                self.focus = FocusArea::Editor;
            }
            "Up" | "Prior" | "Page_Up" => {
                if let Overlay::Palette(state) = &mut self.overlay {
                    if !state.items.is_empty() {
                        state.selected = if state.selected == 0 {
                            state.items.len() - 1
                        } else {
                            state.selected - 1
                        };
                    }
                }
            }
            "Down" | "Next" | "Page_Down" => {
                if let Overlay::Palette(state) = &mut self.overlay {
                    if !state.items.is_empty() {
                        state.selected = (state.selected + 1) % state.items.len();
                    }
                }
            }
            "Return" | "KP_Enter" => {
                let selected = match &self.overlay {
                    Overlay::Palette(s) => s.selected,
                    _ => 0,
                };
                self.accept_palette_item(selected, window, cx);
                return;
            }
            "BackSpace" => {
                let q = match &mut self.overlay {
                    Overlay::Palette(s) => &mut s.query,
                    _ => {
                        cx.notify();
                        return;
                    }
                };
                if mods.control || mods.alt {
                    super::delete_word_backward(q);
                } else {
                    q.pop();
                }
                let query = q.clone();
                self.rebuild_palette(&query);
            }
            "Delete" => {
                let q = match &mut self.overlay {
                    Overlay::Palette(s) => &mut s.query,
                    _ => {
                        cx.notify();
                        return;
                    }
                };
                if mods.control {
                    super::delete_word_forward(q);
                    let query = q.clone();
                    self.rebuild_palette(&query);
                }
            }
            "space" => {
                if !mods.control && !mods.alt {
                    let q = match &self.overlay {
                        Overlay::Palette(s) => s.query.clone(),
                        _ => String::new(),
                    };
                    self.rebuild_palette(&format!("{q} "));
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            let q = match &self.overlay {
                                Overlay::Palette(s) => s.query.clone(),
                                _ => String::new(),
                            };
                            self.rebuild_palette(&format!("{q}{ch}"));
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn input_key(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        match key {
            "Escape" => {
                self.overlay = Overlay::None;
                self.focus = FocusArea::Editor;
            }
            "Return" | "KP_Enter" => {
                self.submit_input(window, cx);
                return;
            }
            "BackSpace" => {
                if let Overlay::Input(state) = &mut self.overlay {
                    if mods.control || mods.alt {
                        super::delete_word_backward(&mut state.value);
                    } else {
                        state.value.pop();
                    }
                }
            }
            "Delete" => {
                if mods.control {
                    if let Overlay::Input(state) = &mut self.overlay {
                        super::delete_word_forward(&mut state.value);
                    }
                }
            }
            "space" => {
                if let Overlay::Input(state) = &mut self.overlay {
                    state.value.push(' ');
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            if let Overlay::Input(state) = &mut self.overlay {
                                state.value.push_str(ch);
                            }
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn confirm_key(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match e.keystroke.key.as_str() {
            "Escape" => {
                self.overlay = Overlay::None;
                cx.notify();
            }
            "Return" | "KP_Enter" => {
                self.confirm_choice(true, window, cx);
            }
            _ => {}
        }
    }

    pub(crate) fn confirm_choice(
        &mut self,
        save: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Overlay::Confirm(state) = std::mem::replace(&mut self.overlay, Overlay::None) else {
            return;
        };
        match state.action {
            ConfirmAction::CloseTab(idx, group) => {
                if save {
                    let has_path = self.docs.get(idx).is_some_and(|o| o.doc.path.is_some());
                    if has_path {
                        if let Some(open) = self.docs.get_mut(idx) {
                            match open.doc.save() {
                                Ok(()) => {
                                    self.status_message =
                                        Some(format!("Saved {}", open.doc.name()));
                                }
                                Err(e) => {
                                    self.status_message = Some(format!("Save failed: {e}"));
                                }
                            }
                        }
                        self.close_tab_in_group_now(idx, group);
                    } else {
                        // Untitled buffer: make it active and ask for a path.
                        self.active = Some(idx);
                        self.save_as_prompt();
                    }
                } else {
                    self.close_tab_in_group_now(idx, group);
                }
            }
            ConfirmAction::DiscardFile {
                rel_path,
                untracked,
            } => {
                if save {
                    self.run_git_action(
                        super::git::GitAction::Discard {
                            rel_path,
                            untracked,
                        },
                        cx,
                    );
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn cancel_confirm(&mut self, cx: &mut Context<Self>) {
        self.overlay = Overlay::None;
        cx.notify();
    }

    // ---- render -----------------------------------------------------------

    pub(crate) fn render_overlay(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let layer = match &self.overlay {
            Overlay::None => return None,
            Overlay::Palette(state) => self.render_palette(state, cx),
            Overlay::Input(state) => self.render_input_prompt(state, cx),
            Overlay::Confirm(state) => self.render_confirm(state, cx),
        };
        Some(
            div()
                .class("overlay")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.overlay = Overlay::None;
                        this.clear_theme_preview();
                        this.focus = FocusArea::Editor;
                        cx.notify();
                    }),
                )
                .child(layer),
        )
    }

    fn render_palette(&self, state: &PaletteState, cx: &mut Context<Self>) -> Div {
        let placeholder = match state.mode {
            PaletteMode::Command => "Type the name of a command to run.",
            PaletteMode::QuickOpen => "Search files by name",
            PaletteMode::Branches => "Switch to a branch",
            PaletteMode::ColorTheme => "Select color theme",
            PaletteMode::IconTheme => "Select file icon theme",
            PaletteMode::Symbols => "Go to symbol in editor",
            PaletteMode::References => "Select reference",
            PaletteMode::CodeActions => "Select a code action",
            PaletteMode::DebugConfigs => "Select a debug configuration",
        };
        let input = if state.query.is_empty() {
            span().class("palette-input placeholder").child(placeholder)
        } else {
            span().class("palette-input").child(state.query.clone())
        };

        let mut list = div().class("palette-list");
        if state.items.is_empty() {
            list = list.child(div().class("palette-empty").child("No matching results"));
        } else {
            let selected = state.selected.min(state.items.len() - 1);
            let start = selected
                .saturating_sub(PALETTE_ROWS / 2)
                .min(state.items.len().saturating_sub(PALETTE_ROWS));
            let end = (start + PALETTE_ROWS).min(state.items.len());
            for i in start..end {
                let item = &state.items[i];
                let active = i == selected;
                let class = if active {
                    "palette-row active"
                } else {
                    "palette-row"
                };
                let mut label = span().class("plabel");
                for (text, matched) in highlight_runs(&item.label, &item.positions) {
                    if matched {
                        label = label.child(span().class("match").child(text));
                    } else {
                        label = label.child(text);
                    }
                }
                let mut row = div()
                    .id(format!("palette-item-{i}"))
                    .class(class)
                    .on_mouse_enter(cx.listener(move |this, _, _, cx| {
                        this.preview_palette_row(i);
                        cx.notify();
                    }))
                    .on_mouse_leave(cx.listener(|this, _, _, cx| {
                        this.clear_theme_preview();
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.accept_palette_item(i, window, cx);
                        }),
                    )
                    .child(label);
                if !item.detail.is_empty() {
                    row = row.child(span().class("pdetail").child(item.detail.clone()));
                }
                list = list.child(row);
            }
        }

        div()
            .class("palette")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().class("palette-input-row").child(input))
            .child(list)
    }

    fn render_input_prompt(&self, state: &InputState, _cx: &mut Context<Self>) -> Div {
        let mut input = span().class(if state.value.is_empty() {
            "palette-input placeholder"
        } else {
            "palette-input"
        });
        if state.value.is_empty() {
            input = input.child("Type a value and press Enter");
        } else {
            input = input.child(state.value.clone());
        }
        div()
            .class("palette-box")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().class("palette-title").child(state.title.clone()))
            .child(div().class("palette-input-row").child(input))
    }

    fn render_confirm(&self, state: &ConfirmState, cx: &mut Context<Self>) -> Div {
        let mut buttons = div().class("confirm-actions").child(
            div()
                .class("btn secondary")
                .on_click(cx.listener(|this, _, _, cx| this.cancel_confirm(cx)))
                .child("Cancel"),
        );
        match state.action {
            ConfirmAction::CloseTab(..) => {
                buttons = buttons
                    .child(
                        div()
                            .class("btn secondary")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_choice(false, window, cx)
                            }))
                            .child("Don't Save"),
                    )
                    .child(
                        div()
                            .class("btn")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_choice(true, window, cx)
                            }))
                            .child("Save"),
                    );
            }
            ConfirmAction::DiscardFile { .. } => {
                buttons = buttons.child(
                    div()
                        .class("btn danger")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.confirm_choice(true, window, cx)
                        }))
                        .child("Discard"),
                );
            }
        }
        div()
            .class("confirm-box")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().class("confirm-message").child(state.message.clone()))
            .child(buttons)
    }
}
