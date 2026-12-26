//! Command palette, quick open, input prompts and confirmation dialogs.

use std::path::PathBuf;

use blenderui::prelude::*;
use serde_json::{Value, json};

use crate::model::commands::COMMANDS;
use crate::model::fuzzy::{fuzzy_match, highlight_runs};
use crate::model::settings::Theme;
use crate::services::exthost::ExtQuickPickItem;

use super::{
    ConfirmAction, ConfirmState, DebugInputState, ExtInputBoxState, ExtQuickPickItemState,
    ExtQuickPickState, FocusArea, InputState, Overlay, PaletteItem, PaletteMode, PalettePayload,
    PaletteState, Workbench,
};

const PALETTE_ROWS: usize = 12;
const MAX_FILE_ITEMS: usize = 200;

impl ExtQuickPickState {
    pub(super) fn new(
        request_id: i64,
        items: Vec<ExtQuickPickItem>,
        title: Option<String>,
        placeholder: Option<String>,
        can_pick_many: bool,
    ) -> Self {
        let checked = items.iter().map(|item| item.picked).collect();
        let mut state = Self {
            request_id,
            title,
            placeholder,
            items: items
                .into_iter()
                .map(|item| ExtQuickPickItemState {
                    label: item.label,
                    description: item.description,
                    detail: item.detail,
                    picked: item.picked,
                })
                .collect(),
            filtered: Vec::new(),
            query: String::new(),
            selected: 0,
            can_pick_many,
            checked,
        };
        state.refilter();
        state
    }

    pub(super) fn refilter(&mut self) {
        let query = self.query.to_lowercase();
        self.filtered = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                query.is_empty()
                    || item.label.to_lowercase().contains(&query)
                    || item
                        .description
                        .as_deref()
                        .is_some_and(|d| d.to_lowercase().contains(&query))
                    || item
                        .detail
                        .as_deref()
                        .is_some_and(|d| d.to_lowercase().contains(&query))
            })
            .map(|(idx, _)| idx)
            .collect();
        if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len().saturating_sub(1);
        }
    }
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
                    } else if let Some(m) = fuzzy_match(query, &label) {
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
                    } else if let Some(m) = fuzzy_match(query, &label) {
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
                    } else if let Some(m) = fuzzy_match(query, &label) {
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
            PaletteMode::WorkspaceSymbols => {
                for sym in &self.workspace_symbols {
                    let kind = crate::services::lsp::symbol_kind_label(sym.kind);
                    let detail = if sym.detail.is_empty() {
                        kind.to_string()
                    } else {
                        format!("{} · {}", sym.detail, kind)
                    };
                    let payload = PalettePayload::Location {
                        path: sym.path.clone(),
                        line: sym.selection.start.line as usize,
                        utf16_col: sym.selection.start.character,
                    };
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label: sym.name.clone(),
                                detail,
                                positions: Vec::new(),
                                payload,
                            },
                        ));
                    } else if let Some(m) = fuzzy_match(query, &sym.name) {
                        scored.push((
                            m.score,
                            PaletteItem {
                                label: sym.name.clone(),
                                detail,
                                positions: m.positions,
                                payload,
                            },
                        ));
                    }
                }
            }
            PaletteMode::References => {
                let mut line_cache: std::collections::HashMap<PathBuf, Vec<String>> =
                    std::collections::HashMap::new();
                for loc in &self.references {
                    let rel = match &self.workspace.root {
                        Some(r) => loc
                            .path
                            .strip_prefix(r)
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|_| loc.path.display().to_string()),
                        None => loc.path.display().to_string(),
                    };
                    let line_no = loc.range.start.line as usize;
                    let mut preview = String::new();
                    if let Some(open) = self.docs.iter().find(|o| {
                        o.doc
                            .path
                            .as_ref()
                            .is_some_and(|p| Workbench::diag_key(p) == Workbench::diag_key(&loc.path))
                    }) {
                        if line_no < open.doc.line_count() {
                            preview = open.doc.line(line_no).trim().to_string();
                        }
                    } else if let Some(lines) = line_cache.get(&loc.path) {
                        if let Some(text) = lines.get(line_no) {
                            preview = text.trim().to_string();
                        }
                    } else if let Ok(text) = std::fs::read_to_string(&loc.path) {
                        let lines: Vec<String> = text.lines().map(str::to_string).collect();
                        if let Some(text) = lines.get(line_no) {
                            preview = text.trim().to_string();
                        }
                        line_cache.insert(loc.path.clone(), lines);
                    }
                    if preview.chars().count() > 80 {
                        preview = preview.chars().take(80).collect::<String>() + "…";
                    }
                    let label = format!(
                        "{}:{}:{}",
                        rel,
                        line_no + 1,
                        loc.range.start.character + 1
                    );
                    let payload = PalettePayload::Location {
                        path: loc.path.clone(),
                        line: line_no,
                        utf16_col: loc.range.start.character,
                    };
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label,
                                detail: preview,
                                positions: Vec::new(),
                                payload,
                            },
                        ));
                    } else if let Some(m) = fuzzy_match(query, &label) {
                        scored.push((
                            m.score,
                            PaletteItem {
                                label,
                                detail: preview,
                                positions: m.positions,
                                payload,
                            },
                        ));
                    }
                }
            }
            PaletteMode::CodeActions => {
                for (i, action) in self.code_actions.iter().enumerate() {
                    let label = action.title.clone();
                    let mut detail = action.kind.clone();
                    if action.is_preferred {
                        detail = if detail.is_empty() {
                            "preferred".to_string()
                        } else {
                            format!("{detail} · preferred")
                        };
                    }
                    let payload = PalettePayload::CodeAction(i);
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
                    } else if let Some(m) = fuzzy_match(query, &label) {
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
                    } else if let Some(m) = fuzzy_match(query, &label) {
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
                    } else if let Some(m) = fuzzy_match(query, &label) {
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
                    } else if let Some(m) = fuzzy_match(query, &label) {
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
                let root = self.workspace.root.clone();
                for path in &self.workspace.file_index {
                    let rel = match &root {
                        Some(r) => path
                            .strip_prefix(r)
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|_| path.display().to_string()),
                        None => path.display().to_string(),
                    };
                    if query.is_empty() {
                        scored.push((
                            0,
                            PaletteItem {
                                label: rel,
                                detail: String::new(),
                                positions: Vec::new(),
                                payload: PalettePayload::File(path.clone()),
                            },
                        ));
                    } else if let Some(m) = fuzzy_match(query, &rel) {
                        scored.push((
                            m.score,
                            PaletteItem {
                                label: rel,
                                detail: String::new(),
                                positions: m.positions,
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

    fn rebuild_palette_query(&mut self, query: &str, cx: &mut Context<Self>) {
        self.rebuild_palette(query);
        if matches!(
            &self.overlay,
            Overlay::Palette(s) if s.mode == PaletteMode::WorkspaceSymbols
        ) {
            self.lsp_request_workspace_symbols(query.to_string(), cx);
        }
    }

    /// Rebuild palette rows from current model state (used when async LSP
    /// results arrive while the palette stays open).
    pub(crate) fn refresh_palette(&mut self) {
        let (mode, query) = match &self.overlay {
            Overlay::Palette(s) => (s.mode, s.query.clone()),
            _ => return,
        };
        let items = self.build_palette_items(mode, &query);
        if let Overlay::Palette(s) = &mut self.overlay {
            s.items = items;
            if s.selected >= s.items.len() {
                s.selected = s.items.len().saturating_sub(1);
            }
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
                self.rebuild_palette_query(&query, cx);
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
                    self.rebuild_palette_query(&query, cx);
                }
            }
            "space" => {
                if !mods.control && !mods.alt {
                    let q = match &self.overlay {
                        Overlay::Palette(s) => s.query.clone(),
                        _ => String::new(),
                    };
                    self.rebuild_palette_query(&format!("{q} "), cx);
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
                            self.rebuild_palette_query(&format!("{q}{ch}"), cx);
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

    pub(crate) fn debug_input_key(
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
                self.submit_debug_input(window, cx);
                return;
            }
            "BackSpace" => {
                if let Overlay::DebugInput(state) = &mut self.overlay {
                    if mods.control || mods.alt {
                        super::delete_word_backward(&mut state.value);
                    } else {
                        state.value.pop();
                    }
                }
            }
            "Delete" => {
                if mods.control {
                    if let Overlay::DebugInput(state) = &mut self.overlay {
                        super::delete_word_forward(&mut state.value);
                    }
                }
            }
            "space" => {
                if let Overlay::DebugInput(state) = &mut self.overlay {
                    state.value.push(' ');
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            if let Overlay::DebugInput(state) = &mut self.overlay {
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
            ConfirmAction::CloseTab(idx) => {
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
                        self.close_tab_now(idx);
                    } else {
                        // Untitled buffer: make it active and ask for a path.
                        self.active = Some(idx);
                        self.save_as_prompt();
                    }
                } else {
                    self.close_tab_now(idx);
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
            Overlay::DebugInput(state) => self.render_debug_input_prompt(state, cx),
            Overlay::Confirm(state) => self.render_confirm(state, cx),
            Overlay::ExtQuickPick(state) => self.render_ext_quick_pick(state, cx),
            Overlay::ExtInputBox(state) => self.render_ext_input_box(state, cx),
        };
        Some(
            div()
                .class("overlay")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        if matches!(
                            this.overlay,
                            Overlay::ExtQuickPick(_) | Overlay::ExtInputBox(_)
                        ) {
                            this.finish_ext_prompt(Value::Null);
                        } else {
                            this.overlay = Overlay::None;
                            this.clear_theme_preview();
                            this.focus = FocusArea::Editor;
                        }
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
            PaletteMode::WorkspaceSymbols => "Go to symbol in workspace",
            PaletteMode::References => "References",
            PaletteMode::CodeActions => "Select a code action",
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

    pub(crate) fn ext_quickpick_key(
        &mut self,
        e: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        match key {
            "Escape" => {
                self.finish_ext_prompt(Value::Null);
            }
            "Up" | "Prior" | "Page_Up" => {
                if let Overlay::ExtQuickPick(state) = &mut self.overlay {
                    state.selected = state.selected.saturating_sub(1);
                }
            }
            "Down" | "Next" | "Page_Down" => {
                if let Overlay::ExtQuickPick(state) = &mut self.overlay {
                    if !state.filtered.is_empty() {
                        state.selected = (state.selected + 1).min(state.filtered.len() - 1);
                    }
                }
            }
            "Return" | "KP_Enter" => {
                let value = match &self.overlay {
                    Overlay::ExtQuickPick(state) => {
                        if state.can_pick_many {
                            let indices: Vec<usize> = state
                                .checked
                                .iter()
                                .enumerate()
                                .filter(|(_, checked)| **checked)
                                .map(|(idx, _)| idx)
                                .collect();
                            json!(indices)
                        } else {
                            match state.filtered.get(state.selected) {
                                Some(idx) => json!(idx),
                                None => Value::Null,
                            }
                        }
                    }
                    _ => Value::Null,
                };
                self.finish_ext_prompt(value);
            }
            "space" => {
                if !mods.control && !mods.alt {
                    if let Overlay::ExtQuickPick(state) = &mut self.overlay {
                        if state.can_pick_many {
                            if let Some(idx) = state.filtered.get(state.selected).copied() {
                                if let Some(checked) = state.checked.get_mut(idx) {
                                    *checked = !*checked;
                                }
                            }
                        } else {
                            state.query.push(' ');
                            state.refilter();
                        }
                    }
                }
            }
            "BackSpace" => {
                if let Overlay::ExtQuickPick(state) = &mut self.overlay {
                    if mods.control || mods.alt {
                        super::delete_word_backward(&mut state.query);
                    } else {
                        state.query.pop();
                    }
                    state.selected = 0;
                    state.refilter();
                }
            }
            "Delete" => {
                if mods.control {
                    if let Overlay::ExtQuickPick(state) = &mut self.overlay {
                        super::delete_word_forward(&mut state.query);
                        state.selected = 0;
                        state.refilter();
                    }
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            if let Overlay::ExtQuickPick(state) = &mut self.overlay {
                                state.query.push_str(ch);
                                state.selected = 0;
                                state.refilter();
                            }
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn ext_input_key(
        &mut self,
        e: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        match key {
            "Escape" => {
                self.finish_ext_prompt(Value::Null);
            }
            "Return" | "KP_Enter" => {
                let value = match &self.overlay {
                    Overlay::ExtInputBox(state) => Value::String(state.value.clone()),
                    _ => Value::Null,
                };
                self.finish_ext_prompt(value);
            }
            "BackSpace" => {
                if let Overlay::ExtInputBox(state) = &mut self.overlay {
                    if mods.control || mods.alt {
                        super::delete_word_backward(&mut state.value);
                    } else {
                        state.value.pop();
                    }
                }
            }
            "Delete" => {
                if mods.control {
                    if let Overlay::ExtInputBox(state) = &mut self.overlay {
                        super::delete_word_forward(&mut state.value);
                    }
                }
            }
            "space" => {
                if !mods.control && !mods.alt {
                    if let Overlay::ExtInputBox(state) = &mut self.overlay {
                        state.value.push(' ');
                    }
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            if let Overlay::ExtInputBox(state) = &mut self.overlay {
                                state.value.push_str(ch);
                            }
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    fn render_ext_quick_pick(&self, state: &ExtQuickPickState, cx: &mut Context<Self>) -> Div {
        let placeholder = state
            .placeholder
            .clone()
            .unwrap_or_else(|| "Select an item".to_string());
        let input = if state.query.is_empty() {
            span().class("palette-input placeholder").child(placeholder)
        } else {
            span().class("palette-input").child(state.query.clone())
        };

        let mut container = div()
            .class("palette")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        if let Some(title) = &state.title {
            container = container.child(div().class("palette-title").child(title.clone()));
        }
        container = container.child(div().class("palette-input-row").child(input));

        let mut list = div().class("palette-list");
        if state.filtered.is_empty() {
            list = list.child(div().class("palette-empty").child("No matching results"));
        } else {
            let selected = state.selected.min(state.filtered.len() - 1);
            let start = selected
                .saturating_sub(PALETTE_ROWS / 2)
                .min(state.filtered.len().saturating_sub(PALETTE_ROWS));
            let end = (start + PALETTE_ROWS).min(state.filtered.len());
            for pos in start..end {
                let idx = state.filtered[pos];
                let item = &state.items[idx];
                let active = pos == selected;
                let class = if active {
                    "palette-row active"
                } else {
                    "palette-row"
                };
                let checked = state.checked.get(idx).copied().unwrap_or(false);
                let label_text = if state.can_pick_many {
                    format!("{} {}", if checked { "☑" } else { "☐" }, item.label)
                } else {
                    item.label.clone()
                };
                let mut row = div()
                    .id(format!("ext-quickpick-{pos}"))
                    .class(class)
                    .on_mouse_enter(cx.listener(move |this, _, _, cx| {
                        if let Overlay::ExtQuickPick(state) = &mut this.overlay {
                            if pos < state.filtered.len() {
                                state.selected = pos;
                            }
                        }
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            let value = match &mut this.overlay {
                                Overlay::ExtQuickPick(state) => {
                                    if idx < state.filtered.len() {
                                        state.selected = idx;
                                    }
                                    if state.can_pick_many {
                                        if let Some(checked) = state.checked.get_mut(idx) {
                                            *checked = !*checked;
                                        }
                                        None
                                    } else {
                                        Some(json!(idx))
                                    }
                                }
                                _ => None,
                            };
                            if let Some(value) = value {
                                this.finish_ext_prompt(value);
                            }
                            cx.notify();
                        }),
                    )
                    .child(span().class("plabel").child(label_text));
                if let Some(desc) = &item.description {
                    row = row.child(span().class("pdetail").child(desc.clone()));
                }
                if let Some(detail) = &item.detail {
                    row = row.child(span().class("pdetail").child(detail.clone()));
                }
                list = list.child(row);
            }
        }
        container.child(list)
    }

    fn render_ext_input_box(&self, state: &ExtInputBoxState, _cx: &mut Context<Self>) -> Div {
        let display = if state.password {
            "•".repeat(state.value.chars().count())
        } else {
            state.value.clone()
        };
        let placeholder = state
            .placeholder
            .clone()
            .unwrap_or_else(|| "Type a value and press Enter".to_string());
        let input = if display.is_empty() {
            span().class("palette-input placeholder").child(placeholder)
        } else {
            span().class("palette-input").child(display)
        };
        let mut container = div()
            .class("palette-box")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        if let Some(title) = &state.title {
            container = container.child(div().class("palette-title").child(title.clone()));
        }
        if let Some(prompt) = &state.prompt {
            container = container.child(div().class("palette-hint").child(prompt.clone()));
        }
        container.child(div().class("palette-input-row").child(input))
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

    fn render_debug_input_prompt(&self, state: &DebugInputState, _cx: &mut Context<Self>) -> Div {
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
            ConfirmAction::CloseTab(_) => {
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
