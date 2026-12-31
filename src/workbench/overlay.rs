//! Command palette, quick open, input prompts and confirmation dialogs.

use blenderui::prelude::*;

use std::borrow::Cow;
use std::path::Path;

use crate::model::commands::COMMANDS;
use crate::model::document::{Encoding, Eol};
use crate::model::fuzzy::{FuzzyMatcher, highlight_runs};
use crate::model::settings::Theme;
use crate::model::syntax::Language;

use super::icons;
use super::text_input::{self, CursorMove};
use super::{
    ConfirmAction, ConfirmState, ExtInputState, ExtPickState, FocusArea, InputPurpose, InputState,
    Overlay, PaletteItem, PaletteMode, PalettePayload, PaletteState, Workbench,
};

const PALETTE_ROWS: usize = 12;
const MAX_FILE_ITEMS: usize = 200;

fn relative_path_cow<'a>(path: &'a Path, root: Option<&Path>) -> Cow<'a, str> {
    let rel = root
        .and_then(|r| path.strip_prefix(r).ok())
        .unwrap_or(path);
    rel.to_string_lossy()
}


/// Render a single-line quick-input value with selection highlight, caret and
/// password masking. The caret is always visible because quick inputs own
/// keyboard focus.
fn render_quick_input_value(
    value: &str,
    cursor: usize,
    anchor: Option<usize>,
    password: bool,
    placeholder: &str,
) -> Div {
    if value.is_empty() {
        let placeholder = if placeholder.is_empty() {
            "Type a value and press Enter"
        } else {
            placeholder
        };
        return span()
            .class("palette-input placeholder")
            .child(placeholder.to_string())
            .child(span().class("caret").child(""));
    }
    let chars: Vec<char> = if password {
        vec!['•'; value.chars().count()]
    } else {
        value.chars().collect()
    };
    let len = chars.len();
    let cursor = cursor.min(len);
    let selected = text_input::selection(len, cursor, anchor);
    let mut el = span().class("palette-input");
    let mut i = 0usize;
    let mut caret_drawn = false;
    while i < len {
        if i == cursor && !caret_drawn {
            el = el.child(span().class("caret").child(""));
            caret_drawn = true;
            continue;
        }
        let is_selected = selected.is_some_and(|(start, end)| i >= start && i < end);
        let mut run = String::new();
        while i < len
            && selected.is_some_and(|(start, end)| i >= start && i < end) == is_selected
        {
            if i == cursor && !caret_drawn {
                break;
            }
            run.push(chars[i]);
            i += 1;
        }
        if run.is_empty() {
            if !caret_drawn {
                el = el.child(span().class("caret").child(""));
                caret_drawn = true;
            }
            continue;
        }
        el = if is_selected {
            el.child(span().class("sel").child(run))
        } else {
            el.child(run)
        };
    }
    if !caret_drawn {
        el = el.child(span().class("caret").child(""));
    }
    el
}

impl Workbench {
    pub(crate) fn open_palette(&mut self, mode: PaletteMode) {
        if !mode.is_hierarchy() {
            self.close_hierarchy();
        }
        if mode != PaletteMode::QuickPick {
            self.cancel_ext_ui_prompts();
        }
        if mode != PaletteMode::ReopenWith {
            self.reopen_with_path = None;
        }
        self.clear_theme_preview();
        let items = self.build_palette_items(mode, "");
        self.overlay = Overlay::Palette(PaletteState {
            mode,
            query: String::new(),
            cursor: 0,
            anchor: None,
            selected: 0,
            items,
        });
        self.focus = FocusArea::Palette;
    }

    pub(crate) fn open_ext_pick(&mut self, state: ExtPickState) {
        self.clear_theme_preview();
        self.overlay = Overlay::ExtPick(state);
        self.focus = FocusArea::Palette;
    }

    pub(crate) fn open_ext_input(&mut self, state: ExtInputState) {
        self.overlay = Overlay::ExtInput(state);
        self.focus = FocusArea::Input;
    }

    pub(crate) fn cancel_ext_ui(&mut self, cx: &mut Context<Self>) {
        let request_id = match &self.overlay {
            Overlay::ExtPick(state) => Some(state.request_id),
            Overlay::ExtInput(state) => Some(state.request_id),
            _ => None,
        };
        self.overlay = Overlay::None;
        self.focus = FocusArea::Editor;
        if let Some(request_id) = request_id {
            if let Some(host) = &self.exthost {
                host.send_ui_response(request_id, serde_json::Value::Null);
            }
        }
        cx.notify();
    }

    fn ext_pick_rebuild(&mut self) {
        let Overlay::ExtPick(state) = &mut self.overlay else {
            return;
        };
        if state.kind == "message" {
            state.filtered = (0..state.items.len()).collect();
            state.selected = 0;
            return;
        }
        let query = state.query.trim().to_lowercase();
        if query.is_empty() {
            state.filtered = (0..state.items.len()).collect();
        } else {
            state.filtered = state
                .items
                .iter()
                .enumerate()
                .filter(|(_, item)| {
                    item.label.to_lowercase().contains(&query)
                        || item.description.to_lowercase().contains(&query)
                        || item.detail.to_lowercase().contains(&query)
                })
                .map(|(idx, _)| idx)
                .collect();
        }
        state.selected = 0;
    }

    fn toggle_ext_pick_selected(&mut self) {
        let item_idx = match &mut self.overlay {
            Overlay::ExtPick(state) => {
                let Some(&item_idx) = state.filtered.get(state.selected) else {
                    return;
                };
                if let Some(checked) = state.checked.get_mut(item_idx) {
                    *checked = !*checked;
                }
                Some(item_idx)
            }
            _ => None,
        };
        let _ = item_idx;
    }

    fn click_ext_pick_row(&mut self, visible_idx: usize, cx: &mut Context<Self>) {
        let item_idx = match &self.overlay {
            Overlay::ExtPick(state) => state.filtered.get(visible_idx).copied(),
            _ => None,
        };
        let Some(item_idx) = item_idx else {
            return;
        };
        let can_pick_many = matches!(&self.overlay, Overlay::ExtPick(s) if s.can_pick_many);
        if can_pick_many {
            if let Overlay::ExtPick(state) = &mut self.overlay {
                if let Some(checked) = state.checked.get_mut(item_idx) {
                    *checked = !*checked;
                }
            }
            cx.notify();
        } else {
            self.accept_ext_pick_item(item_idx, cx);
        }
    }

    fn accept_ext_pick_item(&mut self, item_idx: usize, cx: &mut Context<Self>) {
        let Overlay::ExtPick(state) = std::mem::replace(&mut self.overlay, Overlay::None) else {
            return;
        };
        self.focus = FocusArea::Editor;
        if let Some(host) = &self.exthost {
            host.send_ui_response(state.request_id, serde_json::json!(item_idx));
        }
        cx.notify();
    }

    fn accept_ext_pick_selected(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Overlay::ExtPick(state) = std::mem::replace(&mut self.overlay, Overlay::None) else {
            return;
        };
        self.focus = FocusArea::Editor;
        let value = if state.can_pick_many {
            let mut indices: Vec<usize> = state
                .checked
                .iter()
                .enumerate()
                .filter_map(|(idx, checked)| (*checked).then_some(idx))
                .collect();
            if indices.is_empty() {
                if let Some(&idx) = state.filtered.get(state.selected) {
                    indices.push(idx);
                }
            }
            if indices.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::json!(indices)
            }
        } else if let Some(&idx) = state.filtered.get(state.selected) {
            serde_json::json!(idx)
        } else {
            serde_json::Value::Null
        };
        if let Some(host) = &self.exthost {
            host.send_ui_response(state.request_id, value);
        }
        cx.notify();
    }

    fn accept_ext_input(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Overlay::ExtInput(state) = std::mem::replace(&mut self.overlay, Overlay::None) else {
            return;
        };
        self.focus = FocusArea::Editor;
        let value = if state.kind == "inputBox" {
            serde_json::Value::String(state.value.clone())
        } else {
            let raw = state.value.trim();
            if raw.is_empty() {
                serde_json::Value::Null
            } else {
                let root = self.workspace.root.clone();
                let resolve = |part: &str| -> String {
                    let expanded = super::expand_home(part);
                    let absolute = if expanded.is_absolute() {
                        expanded
                    } else if let Some(root) = &root {
                        root.join(expanded)
                    } else {
                        expanded
                    };
                    absolute.to_string_lossy().into_owned()
                };
                if state.can_select_many {
                    let paths: Vec<String> = raw
                        .split([',', ';', '\n'])
                        .map(str::trim)
                        .filter(|part| !part.is_empty())
                        .map(resolve)
                        .collect();
                    if paths.is_empty() {
                        serde_json::Value::Null
                    } else {
                        serde_json::json!(paths)
                    }
                } else {
                    serde_json::Value::String(resolve(raw))
                }
            }
        };
        if let Some(host) = &self.exthost {
            host.send_ui_response(state.request_id, value);
        }
        cx.notify();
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

    pub(crate) fn build_palette_items(&mut self, mode: PaletteMode, query: &str) -> Vec<PaletteItem> {
        let mut scored: Vec<(i64, PaletteItem)> = Vec::new();
        let mut palette_matcher = (!query.is_empty()).then(|| FuzzyMatcher::new(query));
        match mode {
            PaletteMode::QuickPick => {
                let Some(request) = self.ext_quick_pick.as_ref() else {
                    return Vec::new();
                };
                for (idx, item) in request.items.iter().enumerate() {
                    if item.kind == -1 {
                        continue;
                    }
                    let label = if item.label.is_empty() {
                        "(untitled)".to_string()
                    } else {
                        item.label.clone()
                    };
                    let mut detail = item.description.clone();
                    if !item.detail.is_empty() {
                        if !detail.is_empty() {
                            detail.push_str(" · ");
                        }
                        detail.push_str(&item.detail);
                    }
                    let payload = PalettePayload::ExtQuickPick(idx);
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
            PaletteMode::Command => {
                let palette_ctx = self.key_context();
                for cmd in COMMANDS {
                    if !self.command_palette_visible_for(cmd.id, None, &palette_ctx) {
                        continue;
                    }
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
                        // Nucleo rewards extra trailing candidate text; penalize
                        // label length so "Fold All" beats "Fold All Except
                        // Selected" for the same query, and prefer built-in
                        // commands over extension commands on ties.
                        let score = m.score + 1000 - label.chars().count() as i64;
                        scored.push((
                            score,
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
                    if !self.command_palette_visible_for(&cmd.command, Some(cmd), &palette_ctx) {
                        continue;
                    }
                    let label = match &cmd.category {
                        Some(cat) if !cat.is_empty() => format!("{}: {}", cat, cmd.title),
                        _ => cmd.title.clone(),
                    };
                    let description = cmd
                        .description
                        .as_deref()
                        .map(str::trim)
                        .filter(|description| !description.is_empty());
                    let detail = description.unwrap_or("extension").to_string();
                    let payload = PalettePayload::ExtensionCommand(cmd.command.clone());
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
                        let score = m.score - label.chars().count() as i64;
                        scored.push((
                            score,
                            PaletteItem {
                                label,
                                detail,
                                positions: m.positions,
                                payload,
                            },
                        ));
                    } else if let Some(description) = description {
                        if let Some(score) = palette_matcher
                            .as_mut()
                            .and_then(|matcher| matcher.score(description))
                        {
                            scored.push((
                                score,
                                PaletteItem {
                                    label,
                                    detail,
                                    positions: Vec::new(),
                                    payload,
                                },
                            ));
                        }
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
            PaletteMode::TerminalProfiles | PaletteMode::TerminalDefaultProfile => {
                let select_default = mode == PaletteMode::TerminalDefaultProfile;
                let default_name = self.settings.terminal_default_profile.clone();
                let mut entries: Vec<(String, String, PalettePayload)> = Vec::new();
                let mut fallback_detail = self.shell_label_for_default();
                if default_name.is_none() {
                    fallback_detail.push_str(" · Default");
                }
                entries.push((
                    "Default Shell".to_string(),
                    fallback_detail,
                    if select_default {
                        PalettePayload::TerminalDefaultProfile(None)
                    } else {
                        PalettePayload::TerminalProfile(None)
                    },
                ));
                for profile in self.settings.terminal_profiles.values() {
                    let mut detail = profile.description();
                    if default_name
                        .as_deref()
                        .is_some_and(|name| name.eq_ignore_ascii_case(&profile.name))
                    {
                        detail.push_str(" · Default");
                    }
                    entries.push((
                        profile.name.clone(),
                        detail,
                        if select_default {
                            PalettePayload::TerminalDefaultProfile(Some(profile.name.clone()))
                        } else {
                            PalettePayload::TerminalProfile(Some(profile.name.clone()))
                        },
                    ));
                }
                for (label, detail, payload) in entries {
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
            PaletteMode::ReopenWith => {
                let Some(path) = self.reopen_with_path.clone() else {
                    return Vec::new();
                };
                let (default_id, entries) = self.reopen_with_picker_entries(&path);
                let active_id = self.active_editor_id_for_path(&path);
                for entry in entries {
                    let is_active = active_id.as_deref() == Some(entry.view_type.as_str());
                    let is_default = entry.view_type == default_id;
                    let status = match (is_active, is_default) {
                        (true, true) => "Active and Default",
                        (true, false) => "Active",
                        (false, true) => "Default",
                        (false, false) => "",
                    };
                    let detail = if status.is_empty() {
                        entry.provider
                    } else {
                        format!("{status} · {}", entry.provider)
                    };
                    let label = entry.label;
                    let payload = PalettePayload::ReopenWith {
                        path: path.clone(),
                        view_type: entry.view_type,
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
            PaletteMode::Branches | PaletteMode::MergeBranch | PaletteMode::RebaseBranch => {
                let current = self.git_status.branch.clone();
                for branch in &self.git_branches {
                    let label = branch.clone();
                    let detail = if current.as_deref() == Some(branch.as_str()) {
                        "Current".to_string()
                    } else {
                        String::new()
                    };
                    let payload = match mode {
                        PaletteMode::MergeBranch => {
                            PalettePayload::MergeBranch(branch.clone())
                        }
                        PaletteMode::RebaseBranch => {
                            PalettePayload::RebaseBranch(branch.clone())
                        }
                        _ => PalettePayload::Branch(branch.clone()),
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
            PaletteMode::Stashes | PaletteMode::StashDrop => {
                for (idx, stash) in self.git_status.stashes.iter().enumerate() {
                    let label = stash.clone();
                    let detail = if idx == 0 {
                        "Latest".to_string()
                    } else {
                        String::new()
                    };
                    let payload = if mode == PaletteMode::StashDrop {
                        PalettePayload::StashDrop(idx)
                    } else {
                        PalettePayload::StashApply(idx)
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
            PaletteMode::References => {
                let root = self.workspace.root.clone();
                // Score labels first; only materialize and read line previews
                // for the capped rows that will actually be displayed.
                let mut matched: Vec<(i64, usize, String, Vec<usize>)> = Vec::new();
                for (idx, loc) in self.references.iter().enumerate() {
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
                    if query.is_empty() {
                        matched.push((0, idx, label, Vec::new()));
                    } else if let Some(m) = palette_matcher
                        .as_mut()
                        .and_then(|matcher| matcher.match_candidate(&label))
                    {
                        matched.push((m.score, idx, label, m.positions));
                    }
                }
                if !query.is_empty() {
                    matched.sort_by(|a, b| b.0.cmp(&a.0));
                }
                for (score, ref_idx, label, positions) in
                    matched.into_iter().take(MAX_FILE_ITEMS)
                {
                    let (path, line, utf16_col) = {
                        let loc = &self.references[ref_idx];
                        (
                            loc.path.clone(),
                            loc.range.start.line as usize,
                            loc.range.start.character,
                        )
                    };
                    let detail = self.line_preview(&path, line);
                    scored.push((
                        score,
                        PaletteItem {
                            label,
                            detail,
                            positions,
                            payload: PalettePayload::Location {
                                path,
                                line,
                                utf16_col,
                            },
                        },
                    ));
                }
            }
            PaletteMode::CallHierarchy | PaletteMode::TypeHierarchy => {
                let root = self.workspace.root.clone();
                let Some(state) = self.hierarchy.as_ref() else {
                    return Vec::new();
                };
                let call_hierarchy = state.kind == super::HierarchyKind::Call;
                for (idx, relation) in state.relations.iter().enumerate() {
                    let label = if relation.item.name.is_empty() {
                        "(unnamed)".to_string()
                    } else {
                        relation.item.name.clone()
                    };
                    let mut detail = String::new();
                    if relation.item.kind != 0 {
                        detail.push_str(crate::services::lsp::symbol_kind_label(relation.item.kind));
                    }
                    if !relation.item.detail.is_empty() {
                        if !detail.is_empty() {
                            detail.push_str(" · ");
                        }
                        detail.push_str(&relation.item.detail);
                    }
                    if let Some(path) = &relation.item.path {
                        if !detail.is_empty() {
                            detail.push_str(" · ");
                        }
                        let rel = relative_path_cow(path, root.as_deref());
                        detail.push_str(&format!(
                            "{}:{}",
                            rel,
                            relation.item.selection.start.line + 1
                        ));
                    }
                    if call_hierarchy {
                        if !detail.is_empty() {
                            detail.push_str(" · ");
                        }
                        let sites = relation.ranges.len();
                        detail.push_str(&format!(
                            "{sites} call site{}",
                            if sites == 1 { "" } else { "s" }
                        ));
                    }
                    let payload = PalettePayload::Hierarchy(idx);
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
            PaletteMode::DebugInputPick => {
                if let Some(input) = self
                    .debug
                    .pending_launch
                    .as_ref()
                    .and_then(|pending| pending.queue.first())
                {
                    for (idx, option) in input.options.iter().enumerate() {
                        let label = option.label.clone();
                        let detail = option.description.clone().unwrap_or_default();
                        let payload = PalettePayload::DebugInputOption(idx);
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
            }
            PaletteMode::DebugConfigs => {
                for (idx, config) in self.debug.configs.iter().enumerate() {
                    let label = config.name.clone();
                    let detail = if config.is_compound() {
                        "compound".to_string()
                    } else {
                        format!("{} · {}", config.kind, config.request)
                    };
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
            PaletteMode::Encoding => {
                let current = self.active_doc().map(|open| open.doc.encoding);
                for encoding in Encoding::ALL {
                    let label = encoding.label().to_string();
                    let detail = if current == Some(encoding) {
                        "Current".to_string()
                    } else {
                        String::new()
                    };
                    let payload = PalettePayload::Encoding(encoding);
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
            PaletteMode::Eol => {
                let current = self.active_doc().map(|open| open.doc.eol);
                for eol in Eol::ALL {
                    let label = eol.label().to_string();
                    let detail = if current == Some(eol) {
                        "Current".to_string()
                    } else {
                        eol.description().to_string()
                    };
                    let payload = PalettePayload::Eol(eol);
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
            PaletteMode::Language => {
                let current = self.active_doc().map(|open| open.doc.language);
                for language in Language::all() {
                    let label = language.name().to_string();
                    let detail = if current == Some(language) {
                        "Current".to_string()
                    } else {
                        language.id().to_string()
                    };
                    let payload = PalettePayload::Language(language);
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

    fn line_preview(&mut self, path: &Path, line: usize) -> String {
        if let Some(open) = self
            .docs
            .iter()
            .find(|o| o.doc.path.as_deref() == Some(path))
        {
            if line < open.doc.line_count() {
                return open.doc.line(line).trim().to_string();
            }
            return String::new();
        }
        if let Some(entries) = self.line_preview_cache.get(path) {
            if let Some((_, preview)) = entries.iter().find(|(l, _)| *l == line) {
                return preview.clone();
            }
        }
        let preview = Self::read_line_preview(path, line);
        if self.line_preview_cache.len() >= 256 {
            self.line_preview_cache.clear();
        }
        self.line_preview_cache
            .entry(path.to_path_buf())
            .or_default()
            .push((line, preview.clone()));
        preview
    }

    /// Read one line with a bounded buffer so a large referenced file or a
    /// pathological line cannot stall the UI thread or allocate file-sized
    /// memory during palette filtering.
    fn read_line_preview(path: &Path, line: usize) -> String {
        use std::io::BufRead;
        const MAX_LINE_BYTES: usize = 4096;
        let Ok(file) = std::fs::File::open(path) else {
            return String::new();
        };
        let mut reader = std::io::BufReader::new(file);
        let mut current = 0usize;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let buf = match reader.fill_buf() {
                Ok(buf) if !buf.is_empty() => buf,
                _ => break,
            };
            let newline_pos = memchr::memchr(b'\n', buf);
            if current == line {
                let line_end = newline_pos.unwrap_or(buf.len());
                let room = MAX_LINE_BYTES.saturating_sub(out.len());
                let copy_end = line_end.min(room);
                out.extend_from_slice(&buf[..copy_end]);
                let done = newline_pos.is_some() || out.len() >= MAX_LINE_BYTES;
                if done {
                    break;
                }
                let chunk = buf.len();
                reader.consume(chunk);
            } else if let Some(pos) = newline_pos {
                reader.consume(pos + 1);
                current += 1;
            } else {
                let chunk = buf.len();
                reader.consume(chunk);
            }
        }
        String::from_utf8_lossy(&out).trim().to_string()
    }

    fn rebuild_palette(&mut self, query: &str) {
        let Overlay::Palette(state) = &mut self.overlay else {
            return;
        };
        state.query = query.to_string();
        text_input::normalize(&state.query, &mut state.cursor, &mut state.anchor);
        state.selected = 0;
        let mode = state.mode;
        let items = self.build_palette_items(mode, query);
        if let Overlay::Palette(state) = &mut self.overlay {
            state.items = items;
        }
    }

    fn accept_palette_item(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.with_cursor_history(|this| this.accept_palette_item_inner(idx, window, cx));
    }

    fn accept_palette_item_inner(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Overlay::Palette(state) = std::mem::replace(&mut self.overlay, Overlay::None) else {
            return;
        };
        self.clear_theme_preview();
        self.focus = FocusArea::Editor;
        if state.mode == PaletteMode::QuickPick && state.items.get(idx).is_none() {
            self.resolve_ext_quick_pick(None);
            cx.notify();
            return;
        }
        if let Some(item) = state.items.get(idx) {
            match item.payload.clone() {
                PalettePayload::Command(id) => {
                    self.execute_command(id, window, cx);
                    return;
                }
                PalettePayload::File(path) => {
                    self.load_file(&path);
                }
                PalettePayload::TerminalProfile(name) => {
                    self.start_terminal_with_profile(name.as_deref(), cx);
                    return;
                }
                PalettePayload::TerminalDefaultProfile(name) => {
                    self.set_default_terminal_profile(name.as_deref(), cx);
                    return;
                }
                PalettePayload::Branch(branch) => {
                    self.run_git_action(super::git::GitAction::Checkout(branch), cx);
                    return;
                }
                PalettePayload::MergeBranch(branch) => {
                    self.run_git_action(super::git::GitAction::MergeBranch(branch), cx);
                    return;
                }
                PalettePayload::RebaseBranch(branch) => {
                    self.run_git_action(super::git::GitAction::Rebase(branch), cx);
                    return;
                }
                PalettePayload::StashApply(index) => {
                    self.run_git_action(super::git::GitAction::StashApply(index), cx);
                    return;
                }
                PalettePayload::StashDrop(index) => {
                    self.run_git_action(super::git::GitAction::StashDrop(index), cx);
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
                PalettePayload::DebugInputOption(idx) => {
                    self.debug_submit_launch_pick(idx, cx);
                    return;
                }
                PalettePayload::Location {
                    path,
                    line,
                    utf16_col,
                } => {
                    self.load_file(&path);
                    let target_key = Self::diag_key(&path);
                    let target_idx = self.active.filter(|&idx| {
                        self.docs
                            .get(idx)
                            .and_then(|open| open.doc.path.as_deref())
                            .is_some_and(|p| Self::diag_key(p) == target_key)
                    });
                    if let Some(idx) = target_idx {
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
                        self.sync_navigation_location(
                            super::navigation::NavReason::Navigation,
                        );
                    }
                }
                PalettePayload::Hierarchy(relation_idx) => {
                    self.hierarchy_navigate(relation_idx, cx);
                    return;
                }
                PalettePayload::ExtQuickPick(idx) => {
                    self.resolve_ext_quick_pick(Some(idx));
                    return;
                }
                PalettePayload::ReopenWith { path, view_type } => {
                    self.reopen_with_path = None;
                    self.load_file_with_view_type(&path, Some(&view_type));
                }
                PalettePayload::Encoding(encoding) => {
                    self.change_active_encoding(encoding);
                }
                PalettePayload::Eol(eol) => {
                    self.change_active_eol(eol);
                }
                PalettePayload::Language(language) => {
                    self.change_active_language(language);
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
        let shift = mods.shift;
        let ctrl = mods.control || mods.alt;
        match key {
            "Escape" => {
                if matches!(
                    &self.overlay,
                    Overlay::Palette(state) if state.mode.is_hierarchy()
                ) {
                    if self.hierarchy_back(cx) {
                        return;
                    }
                    self.close_hierarchy();
                }
                if matches!(
                    &self.overlay,
                    Overlay::Palette(state) if state.mode == PaletteMode::QuickPick
                ) {
                    self.resolve_ext_quick_pick(None);
                }
                if matches!(
                    &self.overlay,
                    Overlay::Palette(state) if state.mode == PaletteMode::DebugInputPick
                ) {
                    self.debug_cancel_pending_launch();
                }
                self.overlay = Overlay::None;
                self.reopen_with_path = None;
                self.clear_theme_preview();
                self.focus = FocusArea::Editor;
            }
            "Up" | "Down" | "Prior" | "Next" | "Page_Up" | "Page_Down" => {
                let delta: isize = match key {
                    "Up" | "Prior" | "Page_Up" => -1,
                    _ => 1,
                };
                let page = matches!(key, "Prior" | "Page_Up" | "Next" | "Page_Down");
                if let Overlay::Palette(state) = &mut self.overlay {
                    if !state.items.is_empty() {
                        let step: isize = if page { PALETTE_ROWS as isize } else { 1 };
                        let len = state.items.len() as isize;
                        let next = if delta < 0 {
                            (state.selected as isize - step).rem_euclid(len)
                        } else {
                            (state.selected as isize + step) % len
                        };
                        state.selected = next as usize;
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
            "Left" | "Right" | "Home" | "End" => {
                if let Overlay::Palette(state) = &mut self.overlay {
                    let motion = match key {
                        "Left" => CursorMove::Left { word: ctrl },
                        "Right" => CursorMove::Right { word: ctrl },
                        "Home" => CursorMove::Home,
                        _ => CursorMove::End,
                    };
                    text_input::move_cursor(
                        &state.query,
                        &mut state.cursor,
                        &mut state.anchor,
                        motion,
                        shift,
                    );
                }
            }
            "a" if mods.control && !mods.alt => {
                if let Overlay::Palette(state) = &mut self.overlay {
                    text_input::select_all(&state.query, &mut state.cursor, &mut state.anchor);
                }
            }
            "BackSpace" => {
                let changed = match &mut self.overlay {
                    Overlay::Palette(s) => text_input::backspace(
                        &mut s.query,
                        &mut s.cursor,
                        &mut s.anchor,
                        ctrl,
                    ),
                    _ => false,
                };
                if changed {
                    let query = match &self.overlay {
                        Overlay::Palette(s) => s.query.clone(),
                        _ => String::new(),
                    };
                    self.rebuild_palette(&query);
                }
            }
            "Delete" => {
                let changed = match &mut self.overlay {
                    Overlay::Palette(s) => text_input::delete_forward(
                        &mut s.query,
                        &mut s.cursor,
                        &mut s.anchor,
                        mods.control || mods.alt,
                    ),
                    _ => false,
                };
                if changed {
                    let query = match &self.overlay {
                        Overlay::Palette(s) => s.query.clone(),
                        _ => String::new(),
                    };
                    self.rebuild_palette(&query);
                }
            }
            "space" => {
                if !ctrl {
                    let changed = match &mut self.overlay {
                        Overlay::Palette(s) => text_input::insert_text(
                            &mut s.query,
                            &mut s.cursor,
                            &mut s.anchor,
                            " ",
                        ),
                        _ => false,
                    };
                    if changed {
                        let query = match &self.overlay {
                            Overlay::Palette(s) => s.query.clone(),
                            _ => String::new(),
                        };
                        self.rebuild_palette(&query);
                    }
                }
            }
            _ => {
                if !ctrl {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            let changed = match &mut self.overlay {
                                Overlay::Palette(s) => text_input::insert_text(
                                    &mut s.query,
                                    &mut s.cursor,
                                    &mut s.anchor,
                                    ch,
                                ),
                                _ => false,
                            };
                            if changed {
                                let query = match &self.overlay {
                                    Overlay::Palette(s) => s.query.clone(),
                                    _ => String::new(),
                                };
                                self.rebuild_palette(&query);
                            }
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
        let shift = mods.shift;
        let ctrl = mods.control || mods.alt;
        match key {
            "Escape" => {
                if let Some(request_id) = self.ext_input_request.take() {
                    self.respond_ext_ui(request_id, serde_json::Value::Null);
                }
                if matches!(
                    &self.overlay,
                    Overlay::Input(state) if state.purpose == InputPurpose::DebugLaunchInput
                ) {
                    self.debug_cancel_pending_launch();
                }
                if matches!(
                    &self.overlay,
                    Overlay::Input(state) if state.purpose == InputPurpose::SaveAs
                ) {
                    self.pending_save_all = false;
                }
                if matches!(
                    &self.overlay,
                    Overlay::Input(state)
                        if matches!(
                            state.purpose,
                            InputPurpose::DuplicateActiveFile | InputPurpose::RenameActiveFile
                        )
                ) {
                    self.active_file_prompt = None;
                }
                self.overlay = Overlay::None;
                self.focus = FocusArea::Editor;
            }
            "Return" | "KP_Enter" => {
                self.submit_input(window, cx);
                return;
            }
            "Left" | "Right" | "Home" | "End" => {
                if let Overlay::Input(state) = &mut self.overlay {
                    let motion = match key {
                        "Left" => CursorMove::Left { word: ctrl },
                        "Right" => CursorMove::Right { word: ctrl },
                        "Home" => CursorMove::Home,
                        _ => CursorMove::End,
                    };
                    text_input::move_cursor(
                        &state.value,
                        &mut state.cursor,
                        &mut state.anchor,
                        motion,
                        shift,
                    );
                }
            }
            "a" if mods.control && !mods.alt => {
                if let Overlay::Input(state) = &mut self.overlay {
                    text_input::select_all(&state.value, &mut state.cursor, &mut state.anchor);
                }
            }
            "BackSpace" => {
                if let Overlay::Input(state) = &mut self.overlay {
                    if text_input::backspace(
                        &mut state.value,
                        &mut state.cursor,
                        &mut state.anchor,
                        ctrl,
                    ) {
                        state.validation_message = None;
                    }
                }
            }
            "Delete" => {
                if let Overlay::Input(state) = &mut self.overlay {
                    if text_input::delete_forward(
                        &mut state.value,
                        &mut state.cursor,
                        &mut state.anchor,
                        mods.control || mods.alt,
                    ) {
                        state.validation_message = None;
                    }
                }
            }
            "space" => {
                if !ctrl {
                    if let Overlay::Input(state) = &mut self.overlay {
                        if text_input::insert_text(
                            &mut state.value,
                            &mut state.cursor,
                            &mut state.anchor,
                            " ",
                        ) {
                            state.validation_message = None;
                        }
                    }
                }
            }
            _ => {
                if !ctrl {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            if let Overlay::Input(state) = &mut self.overlay {
                                if text_input::insert_text(
                                    &mut state.value,
                                    &mut state.cursor,
                                    &mut state.anchor,
                                    ch,
                                ) {
                                    state.validation_message = None;
                                }
                            }
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn ext_pick_key(
        &mut self,
        e: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        let is_message =
            matches!(&self.overlay, Overlay::ExtPick(state) if state.kind == "message");
        let ctrl = mods.control || mods.alt;
        match key {
            "Escape" => {
                self.cancel_ext_ui(cx);
                return;
            }
            "Up" | "Down" | "Prior" | "Next" | "Page_Up" | "Page_Down" => {
                let delta: isize = match key {
                    "Up" | "Prior" | "Page_Up" => -1,
                    _ => 1,
                };
                let page = matches!(key, "Prior" | "Page_Up" | "Next" | "Page_Down");
                if let Overlay::ExtPick(state) = &mut self.overlay {
                    if !state.filtered.is_empty() {
                        let step: isize = if page { PALETTE_ROWS as isize } else { 1 };
                        let len = state.filtered.len() as isize;
                        let next = if delta < 0 {
                            (state.selected as isize - step).rem_euclid(len)
                        } else {
                            (state.selected as isize + step) % len
                        };
                        state.selected = next as usize;
                    }
                }
            }
            "Return" | "KP_Enter" => {
                self.accept_ext_pick_selected(window, cx);
                return;
            }
            "space" if matches!(&self.overlay, Overlay::ExtPick(state) if state.can_pick_many) => {
                self.toggle_ext_pick_selected();
            }
            "Left" | "Right" | "Home" | "End" if !is_message => {
                if let Overlay::ExtPick(state) = &mut self.overlay {
                    let motion = match key {
                        "Left" => CursorMove::Left { word: ctrl },
                        "Right" => CursorMove::Right { word: ctrl },
                        "Home" => CursorMove::Home,
                        _ => CursorMove::End,
                    };
                    text_input::move_cursor(
                        &state.query,
                        &mut state.cursor,
                        &mut state.anchor,
                        motion,
                        mods.shift,
                    );
                }
            }
            "a" if mods.control && !mods.alt && !is_message => {
                if let Overlay::ExtPick(state) = &mut self.overlay {
                    text_input::select_all(&state.query, &mut state.cursor, &mut state.anchor);
                }
            }
            "BackSpace" => {
                if !is_message {
                    let changed = if let Overlay::ExtPick(state) = &mut self.overlay {
                        text_input::backspace(
                            &mut state.query,
                            &mut state.cursor,
                            &mut state.anchor,
                            ctrl,
                        )
                    } else {
                        false
                    };
                    if changed {
                        self.ext_pick_rebuild();
                    }
                }
            }
            "Delete" => {
                if !is_message {
                    let changed = if let Overlay::ExtPick(state) = &mut self.overlay {
                        text_input::delete_forward(
                            &mut state.query,
                            &mut state.cursor,
                            &mut state.anchor,
                            ctrl,
                        )
                    } else {
                        false
                    };
                    if changed {
                        self.ext_pick_rebuild();
                    }
                }
            }
            "space" => {
                if !is_message && !ctrl {
                    let changed = if let Overlay::ExtPick(state) = &mut self.overlay {
                        text_input::insert_text(
                            &mut state.query,
                            &mut state.cursor,
                            &mut state.anchor,
                            " ",
                        )
                    } else {
                        false
                    };
                    if changed {
                        self.ext_pick_rebuild();
                    }
                }
            }
            _ => {
                if !is_message && !ctrl {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            let changed = if let Overlay::ExtPick(state) = &mut self.overlay {
                                text_input::insert_text(
                                    &mut state.query,
                                    &mut state.cursor,
                                    &mut state.anchor,
                                    ch,
                                )
                            } else {
                                false
                            };
                            if changed {
                                self.ext_pick_rebuild();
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = &e.keystroke.modifiers;
        let ctrl = mods.control || mods.alt;
        match key {
            "Escape" => {
                self.cancel_ext_ui(cx);
                return;
            }
            "Return" | "KP_Enter" => {
                self.accept_ext_input(window, cx);
                return;
            }
            "Left" | "Right" | "Home" | "End" => {
                if let Overlay::ExtInput(state) = &mut self.overlay {
                    let motion = match key {
                        "Left" => CursorMove::Left { word: ctrl },
                        "Right" => CursorMove::Right { word: ctrl },
                        "Home" => CursorMove::Home,
                        _ => CursorMove::End,
                    };
                    text_input::move_cursor(
                        &state.value,
                        &mut state.cursor,
                        &mut state.anchor,
                        motion,
                        mods.shift,
                    );
                }
            }
            "a" if mods.control && !mods.alt => {
                if let Overlay::ExtInput(state) = &mut self.overlay {
                    text_input::select_all(&state.value, &mut state.cursor, &mut state.anchor);
                }
            }
            "BackSpace" => {
                if let Overlay::ExtInput(state) = &mut self.overlay {
                    text_input::backspace(
                        &mut state.value,
                        &mut state.cursor,
                        &mut state.anchor,
                        ctrl,
                    );
                }
            }
            "Delete" => {
                if let Overlay::ExtInput(state) = &mut self.overlay {
                    text_input::delete_forward(
                        &mut state.value,
                        &mut state.cursor,
                        &mut state.anchor,
                        ctrl,
                    );
                }
            }
            "space" => {
                if !ctrl {
                    if let Overlay::ExtInput(state) = &mut self.overlay {
                        text_input::insert_text(
                            &mut state.value,
                            &mut state.cursor,
                            &mut state.anchor,
                            " ",
                        );
                    }
                }
            }
            _ => {
                if !ctrl {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            if let Overlay::ExtInput(state) = &mut self.overlay {
                                text_input::insert_text(
                                    &mut state.value,
                                    &mut state.cursor,
                                    &mut state.anchor,
                                    ch,
                                );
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
                self.cancel_confirm(cx);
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
                    if self
                        .docs
                        .get(idx)
                        .is_some_and(|open| open.doc.path.is_some())
                    {
                        self.run_save_participants(idx, false);
                    }
                    let outcome = self.docs.get_mut(idx).map(|open| {
                        if open.doc.path.is_none() {
                            return Ok(None);
                        }
                        open.doc.save().map(|()| {
                            let name = open.doc.name().to_string();
                            let path = open.doc.path.clone();
                            Some((name, path))
                        })
                    });
                    match outcome {
                        Some(Ok(Some((name, path)))) => {
                            if !name.is_empty() {
                                self.status_message = Some(format!("Saved {name}"));
                            }
                            self.clear_doc_backup(idx);
                            if let Some(path) = path {
                                self.on_saved_path(&path);
                                self.lsp_did_save(&path);
                                self.exthost_did_save(&path);
                            }
                            self.schedule_session_save();
                            self.close_tab_in_group_now(idx, group);
                        }
                        Some(Err(e)) => {
                            self.status_message = Some(format!("Save failed: {e}"));
                            // Keep the tab open so the user can retry or save elsewhere.
                            self.active = Some(idx);
                        }
                        Some(Ok(None)) => {
                            // Untitled buffer: make it active and ask for a path.
                            self.active = Some(idx);
                            self.save_as_prompt();
                        }
                        None => {}
                    }
                } else {
                    self.close_tab_in_group_now(idx, group);
                }
            }
            ConfirmAction::CloseAll => {
                if save {
                    let all: Vec<usize> = (0..self.docs.len()).collect();
                    if self.save_docs_for_close(&all) {
                        self.close_all_now();
                    }
                } else {
                    self.close_all_now();
                }
            }
            ConfirmAction::CloseFolder => {
                if save {
                    let all: Vec<usize> = (0..self.docs.len()).collect();
                    if self.save_docs_for_close(&all) {
                        self.close_folder_now(cx);
                    }
                } else {
                    self.close_folder_now(cx);
                }
            }
            ConfirmAction::CloseEditors { docs, group } => {
                if !save || self.save_docs_for_close(&docs) {
                    self.close_editors_now(&docs, group);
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
            ConfirmAction::DeletePath { path, .. } => {
                if save {
                    self.delete_explorer_paths(&[path], cx);
                }
            }
            ConfirmAction::DeletePaths { paths } => {
                if save {
                    self.delete_explorer_paths(&paths, cx);
                }
            }
            ConfirmAction::RevertFile(idx) => {
                if save {
                    self.revert_doc_to_disk(idx);
                }
            }
            ConfirmAction::DuplicateActiveFile {
                source,
                destination,
            } => {
                if save {
                    self.duplicate_active_file_confirmed(&source, &destination, cx);
                } else {
                    // Cancelling the overwrite prompt reopens the Duplicate input
                    // with the original destination prefilled.
                    self.duplicate_active_file_after_confirm_cancel(
                        &source,
                        &destination,
                        cx,
                    );
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn cancel_confirm(&mut self, cx: &mut Context<Self>) {
        if let Overlay::Confirm(state) = std::mem::replace(&mut self.overlay, Overlay::None) {
            if let ConfirmAction::DuplicateActiveFile {
                source,
                destination,
            } = state.action
            {
                self.duplicate_active_file_after_confirm_cancel(&source, &destination, cx);
                cx.notify();
                return;
            }
        }
        cx.notify();
    }

    // ---- render -----------------------------------------------------------

    pub(crate) fn render_overlay(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let ext_prompt = matches!(self.overlay, Overlay::ExtPick(_) | Overlay::ExtInput(_));
        let layer = match &self.overlay {
            Overlay::None => return None,
            Overlay::Palette(state) => self.render_palette(state, cx),
            Overlay::Input(state) => self.render_input_prompt(state, cx),
            Overlay::Confirm(state) => self.render_confirm(state, cx),
            Overlay::ExtPick(state) => self.render_ext_pick(state, cx),
            Overlay::ExtInput(state) => self.render_ext_input(state, cx),
        };
        Some(
            div()
                .class("overlay")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| {
                        if ext_prompt {
                            this.cancel_ext_ui(cx);
                        }
                        this.cancel_ext_ui_prompts();
                        this.debug_cancel_pending_launch();
                        this.overlay = Overlay::None;
                        this.reopen_with_path = None;
                        this.clear_theme_preview();
                        this.focus = FocusArea::Editor;
                        cx.notify();
                    }),
                )
                .child(layer),
        )
    }

    fn render_ext_pick(&self, state: &ExtPickState, cx: &mut Context<Self>) -> Div {
        let mut panel = div()
            .class("palette")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        if !state.title.is_empty() {
            panel = panel.child(div().class("palette-title").child(state.title.clone()));
        }
        if state.kind != "message" {
            let input = render_quick_input_value(
                &state.query,
                state.cursor,
                state.anchor,
                false,
                &state.placeholder,
            );
            panel = panel.child(div().class("palette-input-row").child(input));
        }
        let mut list = div().class("palette-list");
        if state.filtered.is_empty() {
            list = list.child(div().class("palette-empty").child("No matching results"));
        } else {
            let selected = state.selected.min(state.filtered.len() - 1);
            let start = selected
                .saturating_sub(PALETTE_ROWS / 2)
                .min(state.filtered.len().saturating_sub(PALETTE_ROWS));
            let end = (start + PALETTE_ROWS).min(state.filtered.len());
            for vis in start..end {
                let item_idx = state.filtered[vis];
                let item = &state.items[item_idx];
                let active = vis == selected;
                let class = if active {
                    "palette-row active"
                } else {
                    "palette-row"
                };
                let mut label = span().class("plabel");
                if state.can_pick_many {
                    let checked = state.checked.get(item_idx).copied().unwrap_or(false);
                    label = label.child(
                        span()
                            .class("palette-check codicon")
                            .child(if checked { icons::CHECK } else { "" }),
                    );
                }
                label = label.child(item.label.clone());
                let mut detail_parts: Vec<String> = Vec::new();
                if !item.description.is_empty() {
                    detail_parts.push(item.description.clone());
                }
                if !item.detail.is_empty() {
                    detail_parts.push(item.detail.clone());
                }
                let mut row = div()
                    .id(format!("ext-pick-item-{vis}"))
                    .class(class)
                    .on_mouse_enter(cx.listener(move |this, _, _, cx| {
                        if let Overlay::ExtPick(state) = &mut this.overlay {
                            state.selected = vis;
                        }
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.click_ext_pick_row(vis, cx);
                        }),
                    )
                    .child(label);
                if !detail_parts.is_empty() {
                    row = row.child(span().class("pdetail").child(detail_parts.join(" · ")));
                }
                list = list.child(row);
            }
        }
        panel.child(list)
    }

    fn render_ext_input(&self, state: &ExtInputState, _cx: &mut Context<Self>) -> Div {
        let mut panel = div()
            .class("palette-box")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        if !state.title.is_empty() {
            panel = panel.child(div().class("palette-title").child(state.title.clone()));
        }
        if !state.message.is_empty() {
            panel = panel.child(div().class("confirm-message").child(state.message.clone()));
        }
        if !state.prompt.is_empty() {
            panel = panel.child(div().class("confirm-message").child(state.prompt.clone()));
        }
        let input = render_quick_input_value(
            &state.value,
            state.cursor,
            state.anchor,
            state.password,
            &state.placeholder,
        );
        panel = panel.child(div().class("palette-input-row").child(input));
        if let Some(validation) = state
            .validation_message
            .as_deref()
            .filter(|message| !message.is_empty())
        {
            panel = panel.child(div().class("confirm-message").child(validation.to_string()));
        }
        panel
    }

    fn render_palette(&self, state: &PaletteState, cx: &mut Context<Self>) -> Div {
        let placeholder = match state.mode {
            PaletteMode::Command => "Type the name of a command to run.".to_string(),
            PaletteMode::QuickOpen => "Search files by name".to_string(),
            PaletteMode::TerminalProfiles => "Select a terminal profile".to_string(),
            PaletteMode::TerminalDefaultProfile => "Select the default terminal profile".to_string(),
            PaletteMode::Branches => "Switch to a branch".to_string(),
            PaletteMode::MergeBranch => "Select a branch to merge into the current branch".to_string(),
            PaletteMode::RebaseBranch => "Select a branch to rebase the current branch onto".to_string(),
            PaletteMode::Stashes => "Select a stash to apply".to_string(),
            PaletteMode::StashDrop => "Select a stash to drop".to_string(),
            PaletteMode::ColorTheme => "Select color theme".to_string(),
            PaletteMode::IconTheme => "Select file icon theme".to_string(),
            PaletteMode::Symbols => "Go to symbol in editor".to_string(),
            PaletteMode::References => "Select reference".to_string(),
            PaletteMode::CodeActions => "Select a code action".to_string(),
            PaletteMode::CallHierarchy | PaletteMode::TypeHierarchy => self
                .hierarchy
                .as_ref()
                .map(|state| {
                    format!(
                        "{} for {} (Escape to go back)",
                        state.direction.label(),
                        state.current.name
                    )
                })
                .unwrap_or_else(|| "Select a hierarchy item".to_string()),
            PaletteMode::DebugConfigs => "Select a debug configuration".to_string(),
            PaletteMode::DebugInputPick => self
                .debug
                .pending_launch
                .as_ref()
                .and_then(|pending| pending.queue.first())
                .and_then(|input| input.description.clone())
                .unwrap_or_else(|| "Select an option".to_string()),
            PaletteMode::ReopenWith => {
                let name = self
                    .reopen_with_path
                    .as_deref()
                    .and_then(Path::file_name)
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                format!("Select editor for '{name}'")
            }
            PaletteMode::Encoding => "Select file encoding".to_string(),
            PaletteMode::Eol => "Select end of line sequence".to_string(),
            PaletteMode::Language => "Select language mode".to_string(),
            PaletteMode::QuickPick => self
                .ext_quick_pick
                .as_ref()
                .map(|request| {
                    if !request.place_holder.is_empty() {
                        request.place_holder.clone()
                    } else if !request.title.is_empty() {
                        request.title.clone()
                    } else {
                        "Select an item".to_string()
                    }
                })
                .unwrap_or_else(|| "Select an item".to_string()),
        };
        let input = render_quick_input_value(
            &state.query,
            state.cursor,
            state.anchor,
            false,
            &placeholder,
        );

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
        let input = render_quick_input_value(
            &state.value,
            state.cursor,
            state.anchor,
            state.password,
            &state.placeholder,
        );
        let mut panel = div()
            .class("palette-box")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(div().class("palette-title").child(state.title.clone()))
            .child(div().class("palette-input-row").child(input));
        if let Some(validation) = state
            .validation_message
            .as_deref()
            .filter(|message| !message.is_empty())
        {
            panel = panel.child(div().class("confirm-message").child(validation.to_string()));
        }
        panel
    }

    fn render_confirm(&self, state: &ConfirmState, cx: &mut Context<Self>) -> Div {
        let mut buttons = div().class("confirm-actions").child(
            div()
                .id("confirm-cancel")
                .class("btn secondary")
                .on_click(cx.listener(|this, _, _, cx| this.cancel_confirm(cx)))
                .child("Cancel"),
        );
        match state.action {
            ConfirmAction::CloseTab(..)
            | ConfirmAction::CloseAll
            | ConfirmAction::CloseFolder
            | ConfirmAction::CloseEditors { .. } => {
                buttons = buttons
                    .child(
                        div()
                            .id("confirm-dont-save")
                            .class("btn secondary")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_choice(false, window, cx)
                            }))
                            .child("Don't Save"),
                    )
                    .child(
                        div()
                            .id("confirm-save")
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
                        .id("confirm-discard")
                        .class("btn danger")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.confirm_choice(true, window, cx)
                        }))
                        .child("Discard"),
                );
            }
            ConfirmAction::DeletePath { .. } | ConfirmAction::DeletePaths { .. } => {
                buttons = buttons.child(
                    div()
                        .id("confirm-delete")
                        .class("btn danger")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.confirm_choice(true, window, cx)
                        }))
                        .child("Delete"),
                );
            }
            ConfirmAction::RevertFile(_) => {
                buttons = buttons.child(
                    div()
                        .id("confirm-revert")
                        .class("btn danger")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.confirm_choice(true, window, cx)
                        }))
                        .child("Revert"),
                );
            }
            ConfirmAction::DuplicateActiveFile { .. } => {
                buttons = buttons.child(
                    div()
                        .id("confirm-replace")
                        .class("btn danger")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.confirm_choice(true, window, cx)
                        }))
                        .child("Replace"),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bucode-overlay-unit-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn quick_pick_with_no_matches_resolves_cancelled() {
        let cfg = temp_dir("quickpick");
        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(None, Some(cfg.clone())))
                })
                .unwrap();
            h.update(cx, |wb, window, cx| {
                wb.ext_quick_pick = Some(crate::workbench::ExtQuickPickRequest {
                    request_id: 7,
                    items: vec![crate::services::exthost::ExtQuickPickItem {
                        label: "Alpha".to_string(),
                        ..Default::default()
                    }],
                    title: "Pick".to_string(),
                    place_holder: String::new(),
                    can_pick_many: false,
                });
                wb.open_palette(PaletteMode::QuickPick);
                wb.rebuild_palette("no-match");
                assert!(matches!(
                    &wb.overlay,
                    Overlay::Palette(state)
                        if state.mode == PaletteMode::QuickPick && state.items.is_empty()
                ));
                wb.accept_palette_item(0, window, cx);
                assert!(matches!(wb.overlay, Overlay::None));
                assert!(wb.ext_quick_pick.is_none());
                assert_eq!(wb.focus, FocusArea::Editor);
            });
        });
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn line_preview_is_bounded_and_cached() {
        let dir = temp_dir("preview");
        let file = dir.join("big.txt");
        let long = "x".repeat(10_000);
        std::fs::write(&file, format!("first\n{long}\nthird")).unwrap();
        assert_eq!(Workbench::read_line_preview(&file, 0), "first");
        assert_eq!(Workbench::read_line_preview(&file, 1).len(), 4096);
        assert_eq!(Workbench::read_line_preview(&file, 2), "third");

        let mut wb = Workbench::new_with_config(None, Some(dir.join("cfg")));
        assert_eq!(wb.line_preview(&file, 0), "first");
        assert_eq!(wb.line_preview(&file, 1).len(), 4096);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(wb.line_preview(&file, 0), "first");
        assert_eq!(wb.line_preview(&file, 1).len(), 4096);
        drop(wb);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn location_activation_does_not_move_unrelated_document_on_open_failure() {
        let dir = temp_dir("loc-guard");
        let file = dir.join("a.txt");
        std::fs::write(&file, "line0\nline1").unwrap();
        let missing = dir.join("missing.txt");
        let cfg = dir.join("cfg");
        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(None, Some(cfg.clone())))
                })
                .unwrap();
            h.update(cx, |wb, window, cx| {
                wb.load_file(&file);
                let before = wb.docs[0].doc.cursor();
                wb.overlay = Overlay::Palette(PaletteState {
                    mode: PaletteMode::References,
                    query: String::new(),
                    cursor: 0,
                    anchor: None,
                    selected: 0,
                    items: vec![PaletteItem {
                        label: "missing".to_string(),
                        detail: String::new(),
                        positions: Vec::new(),
                        payload: PalettePayload::Location {
                            path: missing.clone(),
                            line: 1,
                            utf16_col: 2,
                        },
                    }],
                });
                wb.accept_palette_item(0, window, cx);
                assert_eq!(wb.active, Some(0));
                assert_eq!(wb.docs[0].doc.cursor(), before);
                assert_eq!(wb.docs[0].doc.text(), "line0\nline1");
            });
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopen_with_picker_accept_switches_custom_panel_to_text_editor() {
        let dir = temp_dir("reopen-with");
        let cfg = dir.join("cfg");
        let file = dir.join("sample.foo");
        std::fs::write(&file, "data").unwrap();
        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(None, Some(cfg.clone())))
                })
                .unwrap();
            h.update(cx, |wb, window, cx| {
                let mut ext = crate::services::exthost::ExtensionInfo {
                    id: "acme.foo".to_string(),
                    name: "acme.foo".to_string(),
                    display_name: "Acme Foo".to_string(),
                    enabled: true,
                    ..Default::default()
                };
                ext.custom_editors = vec![crate::services::exthost::CustomEditorContribution {
                    view_type: "acme.foo".to_string(),
                    display_name: "Foo Editor".to_string(),
                    selectors: vec![crate::services::exthost::CustomEditorSelector {
                        filename_pattern: Some("*.foo".to_string()),
                        ..Default::default()
                    }],
                    priority: Some("default".to_string()),
                    extension: Some("acme.foo".to_string()),
                }];
                wb.on_exthost_ready(vec![ext], Vec::new());
                wb.load_file(&file);
                let doc_path = wb.docs[0].doc.path.clone().unwrap();

                let panel_id = "custom-editor".to_string();
                wb.ext_webviews.insert(
                    panel_id.clone(),
                    crate::workbench::ExtWebviewPanel {
                        id: panel_id.clone(),
                        view_type: "acme.foo".to_string(),
                        title: "sample.foo".to_string(),
                        resource_path: Some(doc_path.clone()),
                        ..Default::default()
                    },
                );
                wb.active_webview = Some(panel_id.clone());
                assert!(wb.open_reopen_with_picker());
                {
                    let Overlay::Palette(state) = &wb.overlay else {
                        panic!("expected palette");
                    };
                    assert_eq!(state.mode, PaletteMode::ReopenWith);
                    assert_eq!(state.items.len(), 2);
                    assert_eq!(state.items[0].label, "Text Editor");
                }
                // Picking Text Editor closes the custom panel and activates
                // the text document.
                wb.accept_palette_item(0, window, cx);
                assert!(matches!(wb.overlay, Overlay::None));
                assert!(wb.reopen_with_path.is_none());
                assert_eq!(wb.active_webview, None);
                assert_eq!(
                    wb.active_doc().unwrap().doc.path.as_deref(),
                    Some(doc_path.as_path())
                );
                assert_eq!(wb.focus, FocusArea::Editor);

                // Picking a custom editor without a live host reports the
                // editor as unavailable instead of silently falling back.
                wb.active_webview = Some(panel_id);
                assert!(wb.open_reopen_with_picker());
                wb.accept_palette_item(1, window, cx);
                assert!(matches!(wb.overlay, Overlay::None));
                assert!(wb
                    .status_message
                    .as_deref()
                    .unwrap_or("")
                    .contains("is not available"));
            });
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_all_confirmation_saves_dirty_document_and_closes() {
        let dir = temp_dir("close-all-save");
        let file = dir.join("doc.txt");
        std::fs::write(&file, "hello").unwrap();
        let cfg = dir.join("cfg");
        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(None, Some(cfg.clone())))
                })
                .unwrap();
            h.update(cx, |wb, window, cx| {
                wb.load_file(&file);
                wb.docs[0].doc.insert_text("!");
                wb.request_close_all();
                assert!(matches!(
                    &wb.overlay,
                    Overlay::Confirm(state) if matches!(state.action, ConfirmAction::CloseAll)
                ));
                wb.confirm_choice(true, window, cx);
                assert!(wb.docs.is_empty());
                assert!(matches!(wb.overlay, Overlay::None));
            });
        });
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "!hello");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_save_failure_keeps_tab_and_retry_succeeds() {
        let dir = temp_dir("close-save");
        let file = dir.join("doc.txt");
        std::fs::write(&file, "hello").unwrap();
        let blocked = dir.join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        let cfg = dir.join("cfg");

        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(800.0), px(600.0)),
                })),
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(None, Some(cfg.clone())))
                })
                .unwrap();
            h.update(cx, |wb, window, cx| {
                wb.load_file(&file);
                wb.docs[0].doc.insert_text("!");
                assert!(wb.docs[0].doc.dirty);
                wb.docs[0].doc.path = Some(blocked.clone());
                wb.session_dirty = false;
                wb.overlay = Overlay::Confirm(ConfirmState {
                    message: "Save?".to_string(),
                    action: ConfirmAction::CloseTab(0, 0),
                });
                wb.confirm_choice(true, window, cx);
                assert!(matches!(wb.overlay, Overlay::None));
                assert_eq!(wb.docs.len(), 1);
                assert_eq!(wb.active, Some(0));
                assert!(wb.docs[0].doc.dirty);
                assert!(wb
                    .status_message
                    .as_deref()
                    .unwrap_or("")
                    .starts_with("Save failed:"));
                assert!(!wb.session_dirty);
            });
            h.update(cx, |wb, window, cx| {
                wb.docs[0].doc.path = Some(file.clone());
                wb.overlay = Overlay::Confirm(ConfirmState {
                    message: "Save?".to_string(),
                    action: ConfirmAction::CloseTab(0, 0),
                });
                wb.confirm_choice(true, window, cx);
                assert!(matches!(wb.overlay, Overlay::None));
                assert!(wb.docs.is_empty());
                assert_eq!(wb.active, None);
                assert!(wb
                    .status_message
                    .as_deref()
                    .unwrap_or("")
                    .starts_with("Saved "));
                assert!(wb.session_dirty);
            });
        });
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "!hello");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
