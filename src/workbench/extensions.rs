//! Workbench side of the Bun extension host: lifecycle, document/active-editor
//! sync, command palette contributions, status bar items, applying extension
//! edits, and the Extensions sidebar view.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use blenderui::prelude::*;

use crate::model::debug::normalize_debug_path;
use crate::model::document::{Position, TextDocument, char_col_from_utf16, utf16_col};
use crate::model::launch::parse_configuration_value;
use crate::model::syntax::{GrammarSpec, Language, LanguageSpec};
use crate::services::exthost::{
    ActiveEditorSnapshot, ExtDebugBreakpoint, ExtDebugSession, ExtEdit, ExtFileOperation,
    ExtHostEvent, ExtHostEventCallback, ExtHostMessage, ExtPosition, ExtRange, ExtSelection,
    ExtTextChange, ExtWorkspaceTextEdit, ExtensionHost, ExtensionHostOptions, ExtTreeItem,
    ViewContainerContribution, ViewContribution,
};
use crate::services::lsp::Diagnostic;
use crate::services::{marketplace, vsix};
use serde_json::Value;

use super::{
    ContextMenuTarget, ExtClipboardOp, ExtInputState, ExtLanguagePending, ExtNotification,
    ExtPickState, ExtProgressState, ExtQuickPickRequest, ExtToastNotification, FocusArea,
    InlineActivitySnapshot, InlineCompletionCommand, InlineCompletionItemState,
    InlineCompletionState, InputPurpose, InputState, Overlay, PaletteMode, PanelTab, SidebarView,
    Workbench,
};

/// A pending inline completion request, keyed by extension-host request id.
/// The generation/version/position guard against stale responses after the
/// user edits or moves the cursor.
#[derive(Clone, Debug)]
pub(super) struct ExtInlinePending {
    generation: u64,
    path: PathBuf,
    pos: Position,
    version: u64,
}

/// Expand the common snippet constructs (`${1:default}`, `$1`, `$0`, `\$`)
/// into plain text. Full VS Code tab-stop editing is intentionally out of
/// scope for the inline ghost preview.
pub(super) fn expand_snippet(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && matches!(chars[i + 1], '$' | '}' | '\\')
        {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if chars[i] == '$' {
            if i + 1 < chars.len() && chars[i + 1] == '{' {
                let mut j = i + 2;
                let mut depth = 1usize;
                let mut colon = None;
                while j < chars.len() && depth > 0 {
                    match chars[j] {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        ':' if depth == 1 && colon.is_none() => colon = Some(j),
                        _ => {}
                    }
                    j += 1;
                }
                if j < chars.len() && chars[j] == '}' {
                    if let Some(colon) = colon {
                        let default: String = chars[colon + 1..j].iter().collect();
                        out.push_str(&expand_snippet(&default));
                    }
                    i = j + 1;
                    continue;
                }
            } else if i + 1 < chars.len() && chars[i + 1].is_ascii_digit() {
                i += 2;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}


fn extension_letter_icon(display_name: &str, id: &str) -> Div {
    let letter = display_name
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_uppercase().to_string())
        .unwrap_or_else(|| "E".to_string());
    let palette = [
        rgb(0x3b82f6),
        rgb(0x8b5cf6),
        rgb(0xec4899),
        rgb(0xef4444),
        rgb(0xf59e0b),
        rgb(0x10b981),
        rgb(0x06b6d4),
    ];
    let hash = id
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
    div()
        .class("ext-icon")
        .bg(palette[hash % palette.len()])
        .child(letter)
}

fn open_external_uri(uri: &str) -> Result<(), String> {
    let target = uri.trim();
    if target.is_empty() {
        return Err("empty URI".to_string());
    }
    let mut command = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(target);
        c
    } else if cfg!(target_os = "windows") {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", ""]).arg(target);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(target);
        c
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| format!("cannot launch external opener: {err}"))
}

impl Workbench {
    /// Push enabled extensions' language/grammar contributions into the
    /// global language registry and reclassify already-open documents.
    fn register_extension_languages(&mut self) {
        let mut languages: Vec<LanguageSpec> = Vec::new();
        let mut grammars: Vec<GrammarSpec> = Vec::new();
        for ext in self.extensions.iter().filter(|ext| ext.enabled) {
            for lang in &ext.languages {
                languages.push(LanguageSpec {
                    id: lang.id.clone(),
                    aliases: lang.aliases.clone(),
                    extensions: lang.extensions.clone(),
                    filenames: lang.filenames.clone(),
                    filename_patterns: lang.filename_patterns.clone(),
                    configuration: lang.configuration.clone(),
                });
            }
            for grammar in &ext.grammars {
                grammars.push(GrammarSpec {
                    language: grammar.language.clone(),
                    scope_name: grammar.scope_name.clone(),
                    path: grammar.path.clone(),
                });
            }
        }
        crate::model::syntax::register_extension_languages(&languages, &grammars);
        for idx in 0..self.docs.len() {
            let Some(path) = self.docs[idx].doc.path.clone() else {
                continue;
            };
            let old = self.docs[idx].doc.language;
            let new = Language::from_path(&path);
            if old != new {
                self.lsp_did_close(&path, old);
                self.docs[idx].doc.set_language(new);
                self.docs[idx].minimap = None;
                self.docs[idx].fold_ranges.clear();
                self.docs[idx].folds.clear();
                self.docs[idx].fold_ranges_version = None;
                self.docs[idx].provider_fold_ranges.clear();
                self.docs[idx].provider_fold_ranges_version = None;
                self.lsp_did_open(idx);
            } else {
                // Same language id, but an extension may have contributed a
                // grammar override for a built-in language; re-selecting the
                // language picks up the lazily loaded grammar and drops stale
                // token state.
                self.docs[idx].doc.set_language(new);
                self.docs[idx].minimap = None;
            }
        }
    }

    pub(crate) fn respond_ext_ui(&mut self, request_id: i64, value: Value) {
        if let Some(host) = self.exthost.clone() {
            host.respond_ui(request_id, value);
        }
    }

    /// Cancel any in-flight extension QuickPick/InputBox prompts. The host
    /// resolves their promises with `undefined`/`null`.
    pub(crate) fn cancel_ext_ui_prompts(&mut self) {
        if let Some(request) = self.ext_quick_pick.take() {
            self.respond_ext_ui(request.request_id, Value::Null);
        }
        if let Some(request_id) = self.ext_input_request.take() {
            self.respond_ext_ui(request_id, Value::Null);
        }
    }

    fn push_ext_notification(
        &mut self,
        request_id: Option<i64>,
        level: &str,
        text: &str,
        actions: Vec<String>,
    ) {
        self.notification_counter = self.notification_counter.wrapping_add(1);
        self.notifications.push(ExtToastNotification {
            id: self.notification_counter,
            request_id,
            level: level.to_string(),
            text: text.to_string(),
            actions,
        });
        while self.notifications.len() > 20 {
            let dropped = self.notifications.remove(0);
            if let Some(request_id) = dropped.request_id {
                self.respond_ext_ui(request_id, Value::Null);
            }
        }
    }

    fn open_ext_quick_pick(
        &mut self,
        request_id: i64,
        items: Vec<crate::services::exthost::ExtQuickPickItem>,
        title: String,
        place_holder: String,
        can_pick_many: bool,
        cx: &mut Context<Self>,
    ) {
        self.cancel_ext_ui_prompts();
        self.ext_quick_pick = Some(ExtQuickPickRequest {
            request_id,
            items,
            title,
            place_holder,
            can_pick_many,
        });
        self.open_palette(PaletteMode::QuickPick);
        cx.notify();
    }

    fn open_ext_input_box(
        &mut self,
        request_id: i64,
        title: String,
        prompt: String,
        place_holder: String,
        value: String,
        cx: &mut Context<Self>,
    ) {
        self.cancel_ext_ui_prompts();
        self.ext_input_request = Some(request_id);
        let title = if !prompt.is_empty() {
            prompt
        } else if !title.is_empty() {
            title
        } else {
            "Input".to_string()
        };
        let placeholder = if place_holder.is_empty() {
            "Type a value and press Enter".to_string()
        } else {
            place_holder
        };
        self.overlay = Overlay::Input(InputState {
            title,
            value,
            placeholder,
            purpose: InputPurpose::ExtensionInput,
            password: false,
        });
        self.focus = FocusArea::Input;
        cx.notify();
    }

    pub(crate) fn resolve_ext_quick_pick(&mut self, index: Option<usize>) {
        let Some(request) = self.ext_quick_pick.take() else {
            return;
        };
        let value = match index {
            Some(index) if request.can_pick_many => serde_json::json!([index]),
            Some(index) => serde_json::json!(index),
            None => Value::Null,
        };
        self.respond_ext_ui(request.request_id, value);
    }

    pub(crate) fn render_notifications(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        if self.notifications.is_empty() {
            return None;
        }
        let notifications = self.notifications.clone();
        let mut stack = div().class("notifications");
        for note in notifications {
            let id = note.id;
            let request_id = note.request_id;
            let level_class = match note.level.as_str() {
                "error" => "error",
                "warning" => "warning",
                _ => "info",
            };
            let mut toast = div()
                .id(format!("notification-{id}"))
                .class(format!("notification {level_class}"))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(span().class("notification-text").child(note.text.clone()));
            if !note.actions.is_empty() {
                let mut actions = div().class("notification-actions");
                for (ai, action) in note.actions.iter().enumerate() {
                    let label = action.clone();
                    actions = actions.child(
                        div()
                            .id(format!("notification-action-{id}-{ai}"))
                            .class("notification-action")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.notifications.retain(|n| n.id != id);
                                if let Some(request_id) = request_id {
                                    this.respond_ext_ui(
                                        request_id,
                                        Value::String(label.clone()),
                                    );
                                }
                                cx.notify();
                            }))
                            .child(action.clone()),
                    );
                }
                toast = toast.child(actions);
            }
            toast = toast.child(
                div()
                    .id(format!("notification-close-{id}"))
                    .class("notification-close")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.notifications.retain(|n| n.id != id);
                        if let Some(request_id) = request_id {
                            this.respond_ext_ui(request_id, Value::Null);
                        }
                        cx.notify();
                    }))
                    .child("×"),
            );
            stack = stack.child(toast);
        }
        Some(stack)
    }

    pub(super) fn reset_exthost_for_workspace(&mut self) {
        if let Some(host) = &self.exthost {
            host.shutdown();
        }
        self.exthost = None;
        self.exthost_root = None;
        self.exthost_ready = false;
        self.extensions.clear();
        self.ext_commands.clear();
        self.ext_status_items.clear();
        self.ext_views.clear();
        self.ext_view_containers.clear();
        self.ext_sidebar_container.clear();
        self.ext_context_keys.clear();
        self.ext_tree.clear();
        self.ext_webviews.clear();
        self.ext_webview_views.clear();
        self.ext_progress.clear();
        self.ext_notifications.clear();
        self.context_menu = None;
        if matches!(self.overlay, Overlay::ExtPick(_) | Overlay::ExtInput(_)) {
            self.overlay = Overlay::None;
        }
        self.active_webview = None;
        self.ext_open_docs.clear();
        self.ext_active = None;
        self.ext_active_selection = None;
        self.ext_clipboard.clear();
        crate::model::syntax::clear_runtime_language_configurations();
        self.ext_terminals.clear();
        self.ext_terminal_id = None;
        self.ext_terminal_name = None;
        self.ext_lang_pending.clear();
        self.reset_chat_state();
        self.ext_inline_pending.clear();
        self.inline_completion = None;
        self.inline_auto_pending = false;
        self.inline_generation = self.inline_generation.wrapping_add(1);
        self.inline_activity = None;
        self.ext_language_pending.clear();
        self.reset_extension_folds();
        self.debug.exthost_session_sent = None;
        self.debug.exthost_breakpoints_sent = None;
        self.extension_color_themes.clear();
        self.extension_icon_themes.clear();
        self.preview_color_theme = None;
        self.preview_icon_theme = None;
        let _ = self.rebuild_keymap();
        self.extension_state =
            crate::model::extension_state::ExtensionState::load(
                &self.config_dir,
                self.workspace.root.as_deref(),
            );
        self.apply_theme_state();
    }

    /// Start the Bun extension host once per workspace when an extensions
    /// directory with at least one extension folder exists.
    pub(super) fn ensure_exthost(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.root.clone() else {
            return;
        };
        if self.exthost_root.as_deref() == Some(root.as_path()) {
            return;
        }
        self.exthost_root = Some(root.clone());
        if let Some(host) = self.exthost.take() {
            host.shutdown();
        }
        self.exthost_ready = false;
        self.extensions.clear();
        self.ext_commands.clear();
        self.ext_status_items.clear();
        self.ext_views.clear();
        self.ext_view_containers.clear();
        self.ext_sidebar_container.clear();
        self.ext_context_keys.clear();
        self.ext_tree.clear();
        self.ext_webviews.clear();
        self.ext_webview_views.clear();
        self.ext_progress.clear();
        self.ext_notifications.clear();
        self.context_menu = None;
        if matches!(self.overlay, Overlay::ExtPick(_) | Overlay::ExtInput(_)) {
            self.overlay = Overlay::None;
        }
        self.active_webview = None;
        self.ext_open_docs.clear();
        self.ext_active = None;
        self.ext_active_selection = None;
        self.ext_clipboard.clear();
        crate::model::syntax::clear_runtime_language_configurations();
        self.ext_terminals.clear();
        self.ext_terminal_id = None;
        self.ext_terminal_name = None;
        self.ext_lang_pending.clear();
        self.reset_chat_state();
        self.ext_inline_pending.clear();
        self.inline_completion = None;
        self.inline_auto_pending = false;
        self.inline_generation = self.inline_generation.wrapping_add(1);
        self.inline_activity = None;
        self.ext_language_pending.clear();
        self.reset_extension_folds();
        self.debug.exthost_session_sent = None;
        self.debug.exthost_breakpoints_sent = None;
        self.extension_color_themes.clear();
        self.extension_icon_themes.clear();
        self.apply_theme_state();
        let _ = self.rebuild_keymap();

        let mut candidates = vec![
            self.config_dir.join("extensions"),
            root.join(".bucode").join("extensions"),
            root.join(".vscode").join("extensions"),
        ];
        if self.config_dir == crate::model::settings::config_dir() {
            for dir in crate::services::exthost::vscode_extensions_dirs() {
                if !candidates.contains(&dir) {
                    candidates.push(dir);
                }
            }
        }
        let has_extension = candidates.iter().any(|dir| {
            dir.is_dir()
                && std::fs::read_dir(dir)
                    .map(|it| it.flatten().any(|e| e.path().is_dir()))
                    .unwrap_or(false)
        });
        if !has_extension {
            return;
        }
        let settings = crate::model::settings::raw_settings(&self.config_dir, Some(&root));
        let theme_kind = match self.active_color_theme.kind {
            crate::model::settings::Theme::Dark => "dark",
            crate::model::settings::Theme::Light => "light",
            crate::model::settings::Theme::HighContrast => "high-contrast",
        };
        let options = ExtensionHostOptions::default()
            .with_extensions_dirs(candidates)
            .with_workspace_root(root)
            .with_settings(settings)
            .with_disabled_extensions(self.extension_state.effective_disabled_ids())
            .with_storage_dir(self.config_dir.join("User"))
            .with_theme_kind(theme_kind)
            .with_workbench(true);
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let callback: ExtHostEventCallback = Arc::new(move |event| {
            let sender = sender.clone();
            sender.send(move |app| {
                weak.update(app, |wb, cx| {
                    wb.on_exthost_event(event, cx);
                    cx.notify();
                });
            });
        });
        match ExtensionHost::start(options, callback) {
            Ok(host) => {
                self.exthost = Some(host);
            }
            Err(e) => {
                self.push_output(format!("Extension host failed: {e}"));
                self.status_message = Some(format!("Extension host failed: {e}"));
            }
        }
    }

    /// Push the active color theme kind to the extension host so
    /// `vscode.window.activeColorTheme` and its change event stay accurate.
    pub(super) fn sync_exthost_theme(&self) {
        let Some(host) = &self.exthost else {
            return;
        };
        let kind = match self.active_color_theme.kind {
            crate::model::settings::Theme::Dark => "dark",
            crate::model::settings::Theme::Light => "light",
            crate::model::settings::Theme::HighContrast => "high-contrast",
        };
        host.set_theme_kind(kind);
    }

    /// Rebuild the contributed tree/webview view lists from the current key
    /// context (including extension `setContext` keys) and container filters.
    fn refresh_extension_views(&mut self, reset_tree: bool) {
        let ctx = self.key_context();
        let when_ok = |when: &Option<String>| {
            when.as_deref()
                .map(str::trim)
                .filter(|when| !when.is_empty())
                .map(|when| ctx.eval(when))
                .unwrap_or(true)
        };
        let views: Vec<ViewContribution> = self
            .extensions
            .iter()
            .filter(|ext| ext.enabled)
            .flat_map(|ext| ext.views.iter().cloned())
            .filter(|view| {
                (view.kind == "tree" || view.kind == "webview") && when_ok(&view.when)
            })
            .collect();
        self.ext_views = views;
        let containers: Vec<ViewContainerContribution> = self
            .extensions
            .iter()
            .filter(|ext| ext.enabled)
            .flat_map(|ext| ext.view_containers.iter().cloned())
            .filter(|container| {
                when_ok(&container.when)
                    && self
                        .ext_views
                        .iter()
                        .any(|view| view.container == container.id)
            })
            .collect();
        self.ext_view_containers = containers;
        if reset_tree {
            self.ext_tree.clear();
            self.ext_webview_views.clear();
        }
        let tree_ids: std::collections::HashSet<String> = self
            .ext_views
            .iter()
            .filter(|view| view.kind == "tree")
            .map(|view| view.id.clone())
            .collect();
        self.ext_tree.retain(|id, _| tree_ids.contains(id));
        for view in self.ext_views.iter().filter(|view| view.kind == "tree") {
            self.ext_tree
                .entry(view.id.clone())
                .or_insert_with(|| super::ExtTreeViewState {
                    view_id: view.id.clone(),
                    ..Default::default()
                });
        }
        let webview_ids: std::collections::HashSet<String> = self
            .ext_views
            .iter()
            .filter(|view| view.kind == "webview")
            .map(|view| view.id.clone())
            .collect();
        self.ext_webview_views
            .retain(|id, _| webview_ids.contains(id));
        if self.ext_sidebar_container.is_empty()
            || !self
                .ext_view_containers
                .iter()
                .any(|container| container.id == self.ext_sidebar_container)
        {
            self.ext_sidebar_container = self
                .ext_view_containers
                .first()
                .map(|container| container.id.clone())
                .unwrap_or_default();
        }
    }

    pub(super) fn on_exthost_event(&mut self, event: ExtHostEvent, cx: &mut Context<Self>) {
        match event {
            ExtHostEvent::Ready {
                extensions,
                commands,
            } => {
                self.extensions = extensions;
                self.sync_chat_participants();
                self.ext_context_keys.clear();
                let key_warnings = self.rebuild_keymap();
                if !key_warnings.is_empty() {
                    self.push_output(format!("Keybindings: {}", key_warnings.join("; ")));
                }
                self.ext_commands = commands
                    .into_iter()
                    .filter(|cmd| {
                        cmd.extension
                            .as_deref()
                            .map(|ext_id| {
                                self.extensions
                                    .iter()
                                    .find(|e| e.id == ext_id)
                                    .map(|e| e.enabled)
                                    .unwrap_or(true)
                            })
                            .unwrap_or(true)
                    })
                    .collect();
                self.exthost_ready = true;
                self.push_output(format!(
                    "extension host ready: {} extension(s), {} command(s)",
                    self.extensions.len(),
                    self.ext_commands.len()
                ));
                self.register_extension_languages();
                self.ext_sidebar_container.clear();
                self.refresh_extension_views(true);
                self.ext_open_docs.clear();
                self.ext_active = None;
                self.ext_active_selection = None;
                self.ext_clipboard.clear();
                self.ext_terminals.clear();
                self.ext_terminal_id = None;
                self.ext_terminal_name = None;
                self.reset_extension_folds();
                self.load_extension_themes();
                self.sync_exthost_documents();
            }
            ExtHostEvent::Log { message } => {
                self.push_output(format!("[extension host] {message}"));
            }
            ExtHostEvent::Message { level, text } => {
                self.status_message = Some(format!("{level}: {text}"));
                self.push_output(format!("[{level}] {text}"));
                self.push_ext_notification(None, &level, &text, Vec::new());
            }
            ExtHostEvent::Notification {
                request_id,
                level,
                text,
                items,
            } => {
                self.status_message = Some(format!("{level}: {text}"));
                self.push_output(format!("[{level}] {text}"));
                self.push_ext_notification(Some(request_id), &level, &text, items);
            }
            ExtHostEvent::ShowQuickPick {
                request_id,
                items,
                title,
                place_holder,
                can_pick_many,
            } => {
                self.open_ext_quick_pick(
                    request_id,
                    items,
                    title,
                    place_holder,
                    can_pick_many,
                    cx,
                );
            }
            ExtHostEvent::ShowInputBox {
                request_id,
                title,
                prompt,
                place_holder,
                value,
                password: _,
            } => {
                self.open_ext_input_box(request_id, title, prompt, place_holder, value, cx);
            }
            ExtHostEvent::UiRequest {
                request_id,
                kind,
                title,
                message,
                prompt,
                placeholder,
                value,
                password,
                can_pick_many,
                validation_message,
                level,
                items,
                options,
            } => match kind.as_str() {
                "message"
                    if !options
                        .get("modal")
                        .and_then(Value::as_bool)
                        .unwrap_or(false) =>
                {
                    let detail = options
                        .get("detail")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.ext_notifications.push(ExtNotification {
                        request_id,
                        level: level.unwrap_or_else(|| "info".to_string()),
                        message,
                        detail,
                        items,
                    });
                }
                "message" | "quickPick" | "workspaceFolderPick" => {
                    let is_message = kind == "message";
                    let pick_title = if is_message {
                        if message.is_empty() {
                            title
                        } else if title.is_empty() {
                            message
                        } else {
                            format!("{message} — {title}")
                        }
                    } else {
                        title
                    };
                    let mut state = ExtPickState {
                        request_id,
                        kind: if is_message {
                            "message".to_string()
                        } else {
                            "quickPick".to_string()
                        },
                        title: pick_title,
                        placeholder: if placeholder.is_empty() {
                            if is_message {
                                "Choose an action".to_string()
                            } else {
                                "Select an item".to_string()
                            }
                        } else {
                            placeholder
                        },
                        query: String::new(),
                        filtered: (0..items.len()).collect(),
                        selected: 0,
                        can_pick_many: if is_message { false } else { can_pick_many },
                        checked: items.iter().map(|item| item.picked).collect(),
                        items,
                    };
                    if let Some(first) = state.checked.iter().position(|checked| *checked) {
                        state.selected = first;
                    }
                    self.open_ext_pick(state);
                }
                "inputBox" | "openDialog" | "saveDialog" => {
                    let default_title = match kind.as_str() {
                        "inputBox" => "Input",
                        "openDialog" => "Open",
                        _ => "Save As",
                    };
                    let can_select_many = options
                        .get("canSelectMany")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let state = ExtInputState {
                        request_id,
                        kind,
                        title: if title.is_empty() {
                            default_title.to_string()
                        } else {
                            title
                        },
                        message,
                        prompt,
                        placeholder,
                        value,
                        password,
                        validation_message: validation_message.filter(|m| !m.is_empty()),
                        can_select_many,
                    };
                    self.open_ext_input(state);
                }
                _ => {
                    if let Some(host) = &self.exthost {
                        host.send_ui_response(request_id, Value::Null);
                    }
                }
            },
            ExtHostEvent::ProgressStart {
                request_id,
                title,
                location: _,
                cancellable,
            } => {
                self.ext_progress.insert(
                    request_id,
                    ExtProgressState {
                        title: title.clone(),
                        message: String::new(),
                        value: None,
                        cancellable,
                    },
                );
                self.status_message = Some(if title.is_empty() {
                    "Working…".to_string()
                } else {
                    title
                });
            }
            ExtHostEvent::ProgressUpdate {
                request_id,
                message,
                value,
            } => {
                let mut label = None;
                if let Some(progress) = self.ext_progress.get_mut(&request_id) {
                    if !message.is_empty() {
                        progress.message = message;
                    }
                    if value.is_some() {
                        progress.value = value;
                    }
                    let mut parts: Vec<String> = Vec::new();
                    if !progress.title.is_empty() {
                        parts.push(progress.title.clone());
                    }
                    if !progress.message.is_empty() {
                        parts.push(progress.message.clone());
                    }
                    if let Some(percent) = progress.value {
                        parts.push(format!("{}%", (percent * 100.0).round() as i32));
                    }
                    if !parts.is_empty() {
                        label = Some(parts.join(" — "));
                    }
                }
                if let Some(label) = label {
                    self.status_message = Some(label);
                }
            }
            ExtHostEvent::ProgressEnd { request_id } => {
                self.ext_progress.remove(&request_id);
                if self.ext_progress.is_empty() {
                    self.status_message = None;
                }
            }
            ExtHostEvent::StatusBar {
                id,
                text,
                tooltip,
                command,
                visible,
            } => {
                if visible {
                    self.ext_status_items.insert(
                        id,
                        super::ExtStatusItem {
                            text,
                            tooltip,
                            command,
                            visible,
                        },
                    );
                } else {
                    self.ext_status_items.remove(&id);
                }
            }
            ExtHostEvent::CreateTerminal {
                id,
                name,
                shell_path,
                shell_args,
                cwd,
                env,
            } => {
                self.ext_terminal_create(
                    id,
                    name,
                    shell_path,
                    shell_args,
                    cwd,
                    env,
                    cx,
                );
            }
            ExtHostEvent::TerminalCreate {
                id,
                name,
                shell_path,
                shell_args,
                cwd,
                env,
                pty,
            } => {
                let ext_id = format!("ext-terminal-{id}");
                if pty {
                    self.ext_terminal_create_pty(ext_id, name, id, cx);
                } else {
                    self.ext_terminal_create(
                        ext_id,
                        name,
                        shell_path,
                        shell_args,
                        cwd,
                        env.into_iter().collect(),
                        cx,
                    );
                }
            }
            ExtHostEvent::TerminalSendText {
                id,
                text,
                add_newline,
            } => {
                self.ext_terminal_send_text(
                    &format!("ext-terminal-{id}"),
                    &text,
                    add_newline,
                    cx,
                );
            }
            ExtHostEvent::TerminalShow { id, preserve_focus } => {
                self.ext_terminal_show(&format!("ext-terminal-{id}"), preserve_focus, cx);
            }
            ExtHostEvent::TerminalHide { id } => {
                self.ext_terminal_hide(&format!("ext-terminal-{id}"), cx);
            }
            ExtHostEvent::TerminalDispose { id } => {
                self.ext_terminal_dispose(&format!("ext-terminal-{id}"), cx);
            }
            ExtHostEvent::TerminalPtyWrite { id, data } => {
                self.on_ext_pty_write(id, &data);
            }
            ExtHostEvent::TerminalPtyExit { id, code } => {
                self.on_ext_pty_exit(id, code);
            }
            ExtHostEvent::ApplyEdits {
                request_id,
                path,
                edits,
            } => {
                let ok = self.apply_extension_edits(&path, &edits);
                if let Some(host) = &self.exthost {
                    host.ack_edit(request_id, ok);
                }
                if ok {
                    self.ensure_cursor_visible();
                    self.status_message = Some(format!(
                        "Extension edited {}",
                        path.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string())
                    ));
                }
            }
            ExtHostEvent::InsertSnippet {
                request_id,
                path,
                snippet,
            } => {
                let ok = self.insert_extension_snippet(&path, &snippet);
                if let Some(host) = &self.exthost {
                    host.ack_edit(request_id, ok);
                }
                if ok {
                    self.ensure_cursor_visible();
                    self.status_message = Some(format!(
                        "Extension inserted snippet in {}",
                        path.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string())
                    ));
                }
            }
            ExtHostEvent::ExecuteTask {
                request_id,
                execution_id,
                task,
            } => {
                let task_name = task.name.clone();
                let execution_id_for_prelaunch = execution_id.clone();
                let is_background = task.is_background;
                let is_prelaunch = self
                    .debug
                    .pending_prelaunch
                    .as_ref()
                    .is_some_and(|pending| pending.task_name == task_name);
                let (ok, error) = match self.start_extension_task(execution_id, task, cx) {
                    Ok(()) => (true, None),
                    Err(error) => {
                        self.push_output(format!("[task] start failed: {error}"));
                        (false, Some(error))
                    }
                };
                let error_for_log = error.clone();
                if let Some(host) = &self.exthost {
                    host.ack_task(request_id, ok, error);
                }
                if ok {
                    self.status_message = Some(if is_background {
                        format!("Started background task: {task_name}")
                    } else {
                        format!("Started task: {task_name}")
                    });
                    if is_prelaunch {
                        if is_background {
                            self.debug_prelaunch_task_succeeded(cx);
                        } else if let Some(pending) = self.debug.pending_prelaunch.as_mut() {
                            pending.waiting_exit = true;
                            pending.provider_execution_id =
                                Some(execution_id_for_prelaunch);
                        }
                    }
                } else if is_prelaunch {
                    self.debug_prelaunch_task_failed(
                        format!(
                            "preLaunchTask '{task_name}' failed to start: {}",
                            error_for_log.unwrap_or_else(|| "unknown error".into())
                        ),
                        cx,
                    );
                }
                cx.notify();
            }
            ExtHostEvent::TaskOutput { execution_id, text } => {
                self.on_custom_task_output(&execution_id, &text);
                cx.notify();
            }
            ExtHostEvent::TaskClose {
                execution_id,
                exit_code,
            } => {
                self.on_task_close(&execution_id, exit_code, cx);
                cx.notify();
            }
            ExtHostEvent::TaskTerminate { execution_id } => {
                self.on_task_terminate(&execution_id, cx);
                cx.notify();
            }
            ExtHostEvent::TaskByNameResult {
                request_id,
                ok,
                error,
            } => {
                self.debug_prelaunch_task_lookup_result(request_id, ok, error, cx);
                cx.notify();
            }
            ExtHostEvent::CommandResult {
                request_id,
                ok,
                error,
                result,
            } => {
                if self.debug_command_input_result(request_id, ok, error.clone(), result, cx) {
                    return;
                }
                if !ok {
                    let msg = error.unwrap_or_else(|| "unknown error".into());
                    self.status_message = Some(format!("Extension command failed: {msg}"));
                    self.push_output(format!("[extension] command failed: {msg}"));
                }
            }
            ExtHostEvent::Output { channel, text } => {
                self.push_output(format!("[{channel}] {}", text.trim_end()));
            }
            ExtHostEvent::Diagnostics { path, diagnostics } => {
                let key = Self::diag_key(&path);
                if diagnostics.is_empty() {
                    self.diagnostics.remove(&key);
                } else {
                    let converted = diagnostics
                        .into_iter()
                        .map(|d| Diagnostic {
                            range: crate::services::lsp::LspRange {
                                start: crate::services::lsp::LspPosition {
                                    line: d.start.line,
                                    character: d.start.character,
                                },
                                end: crate::services::lsp::LspPosition {
                                    line: d.end.line,
                                    character: d.end.character,
                                },
                            },
                            severity: Some(d.severity.saturating_add(1).clamp(1, 4)),
                            code: d.code.map(serde_json::Value::String),
                            source: d.source,
                            message: d.message,
                            tags: None,
                        })
                        .collect();
                    self.diagnostics.insert(key, converted);
                }
            }
            ExtHostEvent::SettingUpdate {
                request_id,
                key,
                value,
                target,
            } => {
                let workspace_target = matches!(target, Some(2) | Some(3));
                let mut failure = None;
                if !key.is_empty() {
                    let remove = value.is_null();
                    let result = if workspace_target {
                        self.workspace
                            .root
                            .as_ref()
                            .ok_or_else(|| "no workspace open".to_string())
                            .and_then(|root| {
                                if remove {
                                    crate::model::settings::delete_workspace_setting(root, &key)
                                } else {
                                    crate::model::settings::write_workspace_setting(
                                        root, &key, value,
                                    )
                                }
                            })
                    } else if remove {
                        crate::model::settings::delete_user_setting(&self.config_dir, &key)
                    } else {
                        crate::model::settings::write_user_setting(&self.config_dir, &key, value)
                    };
                    if let Err(err) = result {
                        self.push_output(format!("Extension setting update '{key}' failed: {err}"));
                        failure = Some(err);
                    } else {
                        // Send the refreshed snapshot before acknowledging so
                        // `await update()` observes the new value immediately.
                        self.reload_config();
                        self.status_message = Some(format!(
                            "Setting {}{}: {key}",
                            if remove { "removed" } else { "updated" },
                            if workspace_target { " (workspace)" } else { "" }
                        ));
                    }
                }
                if let Some(host) = &self.exthost {
                    host.ack_setting_update(request_id, failure.is_none(), failure);
                }
            }
            ExtHostEvent::ContextKey { key, value } => {
                if !key.is_empty() {
                    self.ext_context_keys.insert(key, value);
                    self.refresh_extension_views(false);
                }
            }
            ExtHostEvent::TreeProvider { view_id } => {
                let state = self.ext_tree.entry(view_id.clone()).or_insert_with(|| {
                    super::ExtTreeViewState {
                        view_id: view_id.clone(),
                        ..Default::default()
                    }
                });
                // Retry only if an earlier request failed; a root request may
                // already be in flight while the provider registers during
                // lazy onView activation.
                if state.error.is_some() {
                    state.requested = false;
                }
                state.error = None;
            }
            ExtHostEvent::TreeRefresh { view_id } => {
                if let Some(state) = self.ext_tree.get_mut(&view_id) {
                    state.roots.clear();
                    state.children.clear();
                    state.handle_keys.clear();
                    state.pending.clear();
                    state.requested = false;
                    state.error = None;
                }
            }
            ExtHostEvent::TreeChildren {
                request_id: _,
                view_id,
                parent,
                items,
                error,
            } => {
                self.on_ext_tree_children(&view_id, parent, items, error, cx);
            }
            ExtHostEvent::WebviewCreated {
                panel_id,
                view_type,
                title,
            } => {
                self.ext_webviews.insert(
                    panel_id.clone(),
                    super::ExtWebviewPanel {
                        id: panel_id.clone(),
                        view_type,
                        title: title.clone(),
                        ..Default::default()
                    },
                );
                self.active_webview = Some(panel_id.clone());
                self.settings_open = false;
                self.focus = FocusArea::Editor;
                self.status_message = Some(format!("Opened webview: {title}"));
                self.push_output(format!("[webview {panel_id}] created '{title}'"));
            }
            ExtHostEvent::WebviewUpdate { panel_id, html } => {
                if let Some(panel) = self.ext_webviews.get_mut(&panel_id) {
                    panel.html = html;
                } else {
                    self.ext_webviews.insert(
                        panel_id.clone(),
                        super::ExtWebviewPanel {
                            id: panel_id.clone(),
                            title: "Webview".to_string(),
                            html,
                            ..Default::default()
                        },
                    );
                    self.active_webview = Some(panel_id);
                    self.settings_open = false;
                }
            }
            ExtHostEvent::WebviewPostMessage { panel_id, message } => {
                if let Some(panel) = self.ext_webviews.get_mut(&panel_id) {
                    panel.received_messages.push(message.clone());
                }
                self.push_output(format!("[webview {panel_id}] {message}"));
                self.status_message = Some(format!("Webview message: {message}"));
            }
            ExtHostEvent::WebviewReveal { panel_id } => {
                if self.ext_webviews.contains_key(&panel_id) {
                    self.active_webview = Some(panel_id);
                    self.settings_open = false;
                    self.focus = FocusArea::Editor;
                }
            }
            ExtHostEvent::WebviewDispose { panel_id } => {
                self.ext_webviews.remove(&panel_id);
                if self.active_webview.as_deref() == Some(panel_id.as_str()) {
                    self.active_webview = None;
                    self.focus = FocusArea::Editor;
                }
            }
            ExtHostEvent::WebviewViewUpdate { view_id, html } => {
                let view = self
                    .ext_webview_views
                    .entry(view_id.clone())
                    .or_insert_with(|| super::ExtWebviewViewState {
                        view_id: view_id.clone(),
                        ..Default::default()
                    });
                view.html = html;
            }
            ExtHostEvent::WebviewViewPostMessage { view_id, message } => {
                if let Some(view) = self.ext_webview_views.get_mut(&view_id) {
                    view.received_messages.push(message.clone());
                }
                self.push_output(format!("[webview view {view_id}] {message}"));
                self.status_message = Some(format!("Webview view message: {message}"));
            }
            ExtHostEvent::WebviewViewShow { view_id } => {
                if let Some(contribution) = self
                    .ext_views
                    .iter()
                    .find(|view| view.id == view_id)
                    .cloned()
                {
                    if contribution.container == "explorer" {
                        self.sidebar = SidebarView::Explorer;
                    } else {
                        self.sidebar = SidebarView::ExtensionView;
                        self.ext_sidebar_container = contribution.container.clone();
                    }
                    self.sidebar_visible = true;
                    self.focus = FocusArea::Explorer;
                }
            }
            ExtHostEvent::LanguageResponse {
                request_id,
                kind,
                matched,
                ok,
                result,
                error,
            } => {
                if let Some(pending) = self.ext_inline_pending.remove(&request_id) {
                    self.on_inline_completion_response(pending, matched, ok, result, error);
                    return;
                }
                if let Some(pending) = self.ext_language_pending.remove(&request_id) {
                    let value = if ok && matched {
                        result
                    } else {
                        match kind.as_str() {
                            "completion" => {
                                serde_json::json!({ "items": [], "isIncomplete": false })
                            }
                            "definition" | "references" | "documentSymbol" | "formatting"
                            | "rangeFormatting" => serde_json::json!([]),
                            _ => Value::Null,
                        }
                    };
                    self.on_ext_language_response(pending, value);
                    return;
                }
                let Some(tag) = self.ext_lang_pending.remove(&request_id) else {
                    return;
                };
                let response = if !ok {
                    Err(error.unwrap_or_else(|| format!("extension {kind} request failed")))
                } else if matched {
                    Ok(result)
                } else {
                    // No extension provider matched the document selector:
                    // feed an empty result through the shared response path so
                    // status messages and format-on-save behave consistently.
                    Ok(match kind.as_str() {
                        "completion" => serde_json::json!({ "items": [], "isIncomplete": false }),
                        "rename" => serde_json::json!({ "changes": {} }),
                        "definition" | "references" | "documentSymbol" | "formatting"
                        | "rangeFormatting" | "codeAction" => serde_json::json!([]),
                        _ => Value::Null,
                    })
                };
                self.on_lsp_response(tag, response);
            }
            ExtHostEvent::OpenDocument { path } => {
                let root = self.workspace.root.clone();
                let target = if path.is_absolute() {
                    path
                } else if let Some(root) = root {
                    root.join(path)
                } else {
                    path
                };
                if target.is_file() {
                    self.load_file(&target);
                    self.status_message = Some(format!(
                        "Opened {}",
                        target
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| target.display().to_string())
                    ));
                } else {
                    self.status_message =
                        Some(format!("Cannot open {}: file not found", target.display()));
                }
            }
            ExtHostEvent::ShowDocument {
                request_id,
                path,
                selection,
                preserve_focus,
                preview: _,
            } => {
                let target = self.ext_resolved_path(&path);
                let prior_focus = self.focus;
                let mut error = None;
                if target.is_file() {
                    self.load_file(&target);
                    if let Some(selection) = selection {
                        if let Some(idx) = self.ext_doc_index(&target) {
                            let doc = &self.docs[idx].doc;
                            let anchor = Self::doc_position_from_ext(doc, selection.anchor);
                            let active = Self::doc_position_from_ext(doc, selection.active);
                            self.docs[idx].doc.set_selection(anchor, active);
                        }
                    }
                    if preserve_focus {
                        self.focus = prior_focus;
                    }
                    self.ensure_cursor_visible();
                    self.status_message = Some(format!(
                        "Opened {}",
                        target
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| target.display().to_string())
                    ));
                    self.sync_exthost_documents();
                } else {
                    error = Some(format!("file not found: {}", target.display()));
                    self.status_message =
                        Some(format!("Cannot open {}: file not found", target.display()));
                }
                if let Some(host) = &self.exthost {
                    host.ack_request(request_id, error.is_none(), error);
                }
            }
            ExtHostEvent::SaveDocument { request_id, path } => {
                let target = self.ext_resolved_path(&path);
                let result = match self.ext_doc_index(&target) {
                    Some(idx) => self.save_ext_document_direct(idx),
                    None => Err(format!("document is not open: {}", target.display())),
                };
                if let Err(err) = &result {
                    self.status_message = Some(format!("Save failed: {err}"));
                }
                if let Some(host) = &self.exthost {
                    host.ack_request(request_id, result.is_ok(), result.err());
                }
            }
            ExtHostEvent::SaveAll { request_id, paths } => {
                let targets: Vec<PathBuf> = if paths.is_empty() {
                    self.docs
                        .iter()
                        .filter_map(|o| o.doc.path.clone())
                        .collect()
                } else {
                    paths
                        .iter()
                        .map(|p| self.ext_resolved_path(p))
                        .collect()
                };
                let mut failure = None;
                for target in targets {
                    if let Some(idx) = self.ext_doc_index(&target) {
                        if let Err(err) = self.save_ext_document_direct(idx) {
                            failure = Some(err);
                            break;
                        }
                    }
                }
                if let Some(err) = &failure {
                    self.status_message = Some(format!("Save all failed: {err}"));
                }
                if let Some(host) = &self.exthost {
                    host.ack_request(request_id, failure.is_none(), failure);
                }
            }
            ExtHostEvent::ApplyWorkspaceEdit {
                request_id,
                edits,
                file_operations,
            } => {
                let result = self.apply_ext_workspace_edit(&edits, &file_operations);
                match &result {
                    Ok(()) => {
                        self.workspace.reload();
                        self.status_message = Some("Applied workspace edit".to_string());
                    }
                    Err(err) => {
                        self.status_message = Some(format!("Workspace edit failed: {err}"));
                    }
                }
                if let Some(host) = &self.exthost {
                    host.ack_request(request_id, result.is_ok(), result.err());
                }
            }
            ExtHostEvent::ClipboardRead { request_id } => {
                self.ext_clipboard.push(ExtClipboardOp::Read(request_id));
            }
            ExtHostEvent::ClipboardWrite { request_id, text } => {
                self.ext_clipboard
                    .push(ExtClipboardOp::Write(request_id, text));
            }
            ExtHostEvent::OpenExternal { request_id, uri } => {
                match open_external_uri(&uri) {
                    Ok(()) => {
                        if let Some(host) = &self.exthost {
                            host.ack_request(request_id, true, None);
                        }
                        self.status_message = Some(format!("Opened externally: {uri}"));
                    }
                    Err(err) => {
                        if let Some(host) = &self.exthost {
                            host.ack_request(request_id, false, Some(err.clone()));
                        }
                        self.status_message = Some(format!("Failed to open URI: {err}"));
                    }
                }
            }
            ExtHostEvent::OutputShow {
                channel: _,
                preserve_focus,
            } => {
                self.panel_visible = true;
                self.panel_tab = PanelTab::Output;
                if !preserve_focus
                    && matches!(self.focus, FocusArea::Terminal | FocusArea::DebugConsole)
                {
                    self.focus = FocusArea::Editor;
                }
            }
            ExtHostEvent::DebugStart {
                request_id,
                name,
                configuration,
                folder: _,
            } => {
                let result = self.handle_ext_debug_start(name, configuration, cx);
                match result {
                    Ok(Some(true)) => {
                        self.sync_exthost_debug();
                        self.send_debug_ack(request_id, true, None, None);
                    }
                    Ok(Some(false)) => {
                        let error = self.status_message.clone().unwrap_or_else(|| {
                            "debug session did not start".into()
                        });
                        self.sync_exthost_debug();
                        self.send_debug_ack(request_id, false, Some(error), None);
                    }
                    Ok(None) => {
                        if let Some(pending) = self.debug.pending_descriptor.as_mut() {
                            pending.ext_start_request = Some(request_id);
                        }
                        self.sync_exthost_debug();
                    }
                    Err(error) => {
                        self.push_output(format!("[extension] startDebugging failed: {error}"));
                        self.sync_exthost_debug();
                        self.send_debug_ack(request_id, false, Some(error), None);
                    }
                }
            }
            ExtHostEvent::DebugStop {
                request_id,
                session_id,
            } => match self.handle_ext_debug_stop(session_id, cx) {
                Ok(()) => {
                    self.sync_exthost_debug();
                    self.send_debug_ack(request_id, true, None, None);
                }
                Err(error) => {
                    self.push_output(format!("[extension] stopDebugging failed: {error}"));
                    self.send_debug_ack(request_id, false, Some(error), None);
                }
            },
            ExtHostEvent::DebugAddBreakpoints {
                request_id,
                breakpoints,
            } => match self.handle_ext_debug_add_breakpoints(&breakpoints, cx) {
                Ok(list) => {
                    self.sync_exthost_debug();
                    self.send_debug_ack(request_id, true, None, Some(list));
                }
                Err(error) => {
                    self.push_output(format!("[extension] addBreakpoints failed: {error}"));
                    let list = self.current_ext_debug_breakpoints();
                    self.send_debug_ack(request_id, false, Some(error), Some(list));
                }
            },
            ExtHostEvent::DebugRemoveBreakpoints {
                request_id,
                breakpoints,
            } => match self.handle_ext_debug_remove_breakpoints(&breakpoints, cx) {
                Ok(list) => {
                    self.sync_exthost_debug();
                    self.send_debug_ack(request_id, true, None, Some(list));
                }
                Err(error) => {
                    self.push_output(format!("[extension] removeBreakpoints failed: {error}"));
                    let list = self.current_ext_debug_breakpoints();
                    self.send_debug_ack(request_id, false, Some(error), Some(list));
                }
            },
            ExtHostEvent::DebugConsoleAppend {
                session_id,
                text,
                newline,
            } => {
                let matches_session = session_id.as_deref().is_none_or(|id| {
                    self.current_ext_debug_session()
                        .is_some_and(|session| session.id == id)
                });
                if matches_session {
                    self.debug.push_console_append(&text, newline);
                    cx.notify();
                }
            }
            ExtHostEvent::DebugProvideConfigurationsResult {
                request_id,
                configurations,
                error,
            } => {
                self.debug_provide_configurations_result(
                    request_id,
                    configurations,
                    error,
                    cx,
                );
            }
            ExtHostEvent::DebugResolveConfigurationResult {
                request_id,
                configuration,
                error,
            } => {
                self.debug_provider_resolve_result(
                    request_id,
                    configuration,
                    error,
                    cx,
                );
            }
            ExtHostEvent::DebugAdapterDescriptorResult {
                request_id,
                descriptor,
                error,
            } => {
                self.debug_adapter_descriptor_result(
                    request_id,
                    descriptor,
                    error,
                    cx,
                );
            }
            ExtHostEvent::LanguageConfiguration {
                language_id,
                configuration,
            } => {
                crate::model::syntax::set_runtime_language_configuration(
                    &language_id,
                    configuration,
                );
                cx.notify();
            }
            ExtHostEvent::ChatPart { request_id, part } => {
                self.on_chat_part(request_id, part);
            }
            ExtHostEvent::ChatFollowups { request_id, items } => {
                self.on_chat_followups(request_id, items);
            }
            ExtHostEvent::ChatDone {
                request_id,
                ok,
                error,
                cancelled,
                metadata: _,
            } => {
                self.on_chat_done(request_id, ok, error, cancelled);
            }
            ExtHostEvent::Exited { code } => {
                self.exthost = None;
                self.exthost_ready = false;
                self.ext_terminal_id = None;
                self.ext_terminal_name = None;
                self.ext_debug_config_request = None;
                self.ext_language_pending.clear();
                self.extensions.clear();
                self.ext_commands.clear();
                self.ext_status_items.clear();
                self.ext_views.clear();
                self.ext_view_containers.clear();
                self.ext_sidebar_container.clear();
                self.ext_context_keys.clear();
                self.ext_tree.clear();
                self.ext_webviews.clear();
        self.ext_webview_views.clear();
                self.ext_progress.clear();
                self.ext_notifications.clear();
                self.context_menu = None;
                if matches!(self.overlay, Overlay::ExtPick(_) | Overlay::ExtInput(_)) {
                    self.overlay = Overlay::None;
                }
                self.active_webview = None;
                self.ext_open_docs.clear();
                self.ext_active = None;
                self.ext_active_selection = None;
                self.ext_clipboard.clear();
                crate::model::syntax::clear_runtime_language_configurations();
                self.ext_terminals.clear();
                self.ext_lang_pending.clear();
                self.reset_chat_state();
                self.ext_inline_pending.clear();
                self.inline_completion = None;
                self.inline_auto_pending = false;
                self.inline_generation = self.inline_generation.wrapping_add(1);
                self.debug.exthost_session_sent = None;
                self.debug.exthost_breakpoints_sent = None;
                self.extension_color_themes.clear();
                self.extension_icon_themes.clear();
                self.apply_theme_state();
                let _ = self.rebuild_keymap();
                self.push_output(format!("extension host exited ({code:?})"));
            }
        }
    }

    pub(super) fn respond_ext_notification(
        &mut self,
        request_id: i64,
        index: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        self.ext_notifications
            .retain(|notification| notification.request_id != request_id);
        if let Some(host) = &self.exthost {
            let value = match index {
                Some(index) => Value::from(index as i64),
                None => Value::Null,
            };
            host.send_ui_response(request_id, value);
        }
        cx.notify();
    }

    pub(super) fn render_ext_notifications(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        if self.ext_notifications.is_empty() {
            return None;
        }
        let notifications = self.ext_notifications.clone();
        let mut stack = div()
            .class("ext-notifications")
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        for notification in notifications {
            let request_id = notification.request_id;
            let mut card = div()
                .id(format!("ext-notification-{request_id}"))
                .class(format!("ext-notification level-{}", notification.level))
                .child(
                    div()
                        .class("ext-notification-header")
                        .child(
                            span()
                                .class("ext-notification-message")
                                .child(notification.message.clone()),
                        )
                        .child(
                            div()
                                .id(format!("ext-notification-{request_id}-close"))
                                .class("ext-notification-close")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.respond_ext_notification(request_id, None, cx);
                                }))
                                .child("×"),
                        ),
                );
            if !notification.detail.is_empty() {
                card = card.child(
                    div()
                        .class("ext-notification-detail")
                        .child(notification.detail.clone()),
                );
            }
            if !notification.items.is_empty() {
                let mut actions = div().class("ext-notification-actions");
                for (index, item) in notification.items.iter().enumerate() {
                    let label = if item.label.is_empty() {
                        "OK".to_string()
                    } else {
                        item.label.clone()
                    };
                    actions = actions.child(
                        div()
                            .id(format!("ext-notification-{request_id}-action-{index}"))
                            .class("ext-notification-action")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.respond_ext_notification(request_id, Some(index), cx);
                            }))
                            .child(label),
                    );
                }
                card = card.child(actions);
            }
            stack = stack.child(card);
        }
        Some(stack)
    }

    fn on_ext_tree_children(
        &mut self,
        view_id: &str,
        parent: Option<String>,
        items: Vec<ExtTreeItem>,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let mut auto_requests: Vec<String> = Vec::new();
        if let Some(state) = self.ext_tree.get_mut(view_id) {
            state.error = error;
            let nodes: Vec<super::ExtTreeItemNode> = items
                .into_iter()
                .map(super::ExtTreeItemNode::from_contribution)
                .collect();
            let parent_key = parent
                .as_ref()
                .and_then(|handle| state.handle_keys.get(handle).cloned());
            if let Some(key) = parent_key.clone() {
                state.pending.remove(&key);
                state.children.insert(key, nodes.clone());
            } else if parent.is_none() {
                state.roots = nodes.clone();
                state.requested = true;
                state.pending.clear();
            }
            for node in &nodes {
                state
                    .handle_keys
                    .insert(node.handle.clone(), node.key.clone());
                if node.collapsible_state == 2 {
                    state.expanded.insert(node.key.clone());
                }
                if node.is_collapsible()
                    && state.expanded.contains(&node.key)
                    && !state.children.contains_key(&node.key)
                    && !state.pending.contains(&node.key)
                {
                    state.pending.insert(node.key.clone());
                    auto_requests.push(node.handle.clone());
                }
            }
        }
        for handle in auto_requests {
            self.request_ext_tree_children(view_id, Some(handle), cx);
        }
    }

    pub(crate) fn request_ext_tree_children(
        &mut self,
        view_id: &str,
        parent: Option<String>,
        _cx: &mut Context<Self>,
    ) {
        let Some(host) = self.exthost.clone() else {
            return;
        };
        self.ext_tree_request_counter += 1;
        let request_id = self.ext_tree_request_counter;
        host.request_tree_children(view_id, parent.as_deref(), request_id);
        let state = self
            .ext_tree
            .entry(view_id.to_string())
            .or_insert_with(|| super::ExtTreeViewState {
                view_id: view_id.to_string(),
                ..Default::default()
            });
        if let Some(handle) = parent {
            if let Some(key) = state.handle_keys.get(&handle).cloned() {
                state.pending.insert(key);
            }
        } else {
            state.requested = true;
        }
    }

    pub(crate) fn ensure_ext_tree_root(&mut self, view_id: &str, cx: &mut Context<Self>) {
        if self.exthost.is_none() {
            return;
        }
        let state = self.ext_tree.entry(view_id.to_string()).or_insert_with(|| {
            super::ExtTreeViewState {
                view_id: view_id.to_string(),
                ..Default::default()
            }
        });
        if state.requested {
            return;
        }
        self.request_ext_tree_children(view_id, None, cx);
    }

    pub(crate) fn toggle_ext_tree_node(
        &mut self,
        view_id: &str,
        key: &str,
        handle: &str,
        cx: &mut Context<Self>,
    ) {
        let mut need_request = false;
        if let Some(state) = self.ext_tree.get_mut(view_id) {
            if state.expanded.contains(key) {
                state.expanded.remove(key);
            } else {
                state.expanded.insert(key.to_string());
                if !state.children.contains_key(key) && !state.pending.contains(key) {
                    need_request = true;
                }
            }
        }
        if need_request {
            self.request_ext_tree_children(view_id, Some(handle.to_string()), cx);
        }
        cx.notify();
    }

    pub(crate) fn ensure_ext_webview_view(&mut self, view_id: &str) {
        if self.exthost.is_none() {
            return;
        }
        let entry = self
            .ext_webview_views
            .entry(view_id.to_string())
            .or_insert_with(|| super::ExtWebviewViewState {
                view_id: view_id.to_string(),
                ..Default::default()
            });
        if entry.requested {
            return;
        }
        entry.requested = true;
        if let Some(host) = self.exthost.clone() {
            host.resolve_webview_view(view_id);
        }
    }

    pub(crate) fn send_webview_view_message(
        &mut self,
        view_id: &str,
        message: Value,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.exthost.clone() else {
            self.status_message = Some("Extension host is not running".into());
            cx.notify();
            return;
        };
        if let Some(view) = self.ext_webview_views.get_mut(view_id) {
            view.sent_messages.push(message.clone());
        }
        host.webview_view_message(view_id, message.clone());
        self.status_message = Some(format!("Webview view sent: {message}"));
        cx.notify();
    }

    pub(crate) fn send_webview_message(
        &mut self,
        panel_id: &str,
        message: Value,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.exthost.clone() else {
            self.status_message = Some("Extension host is not running".into());
            cx.notify();
            return;
        };
        if let Some(panel) = self.ext_webviews.get_mut(panel_id) {
            panel.sent_messages.push(message.clone());
        }
        host.webview_message(panel_id, message.clone());
        self.status_message = Some(format!("Webview sent: {message}"));
        cx.notify();
    }

    /// Restore a serialized webview panel from persisted state. The extension
    /// host activates `onWebviewPanel:<viewType>` and invokes the registered
    /// `WebviewPanelSerializer`; subsequent updates arrive as normal
    /// `WebviewUpdate` events keyed by `panel_id`.
    pub fn restore_webview_panel(
        &mut self,
        panel_id: &str,
        view_type: &str,
        title: &str,
        state: Value,
        cx: &mut Context<Self>,
    ) {
        self.ext_webviews.insert(
            panel_id.to_string(),
            super::ExtWebviewPanel {
                id: panel_id.to_string(),
                view_type: view_type.to_string(),
                title: title.to_string(),
                ..Default::default()
            },
        );
        self.active_webview = Some(panel_id.to_string());
        self.settings_open = false;
        self.focus = FocusArea::Editor;
        if let Some(host) = self.exthost.clone() {
            host.restore_webview_panel(panel_id, view_type, title, state);
        }
        cx.notify();
    }

    /// Launch a contributed terminal profile through its registered
    /// `window.registerTerminalProfileProvider` provider. The extension host
    /// lazily activates `onTerminalProfile:<id>` extensions; terminal creation
    /// arrives as the usual `TerminalCreate` / `TerminalShow` events.
    pub fn launch_terminal_profile(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(host) = self.exthost.clone() else {
            self.status_message = Some("Extension host is not running".into());
            cx.notify();
            return;
        };
        if !host.launch_terminal_profile(id) {
            self.status_message = Some("Extension host is not running".into());
        }
        cx.notify();
    }

    pub(crate) fn close_ext_webview(&mut self, panel_id: &str, cx: &mut Context<Self>) {
        self.ext_webviews.remove(panel_id);
        if self.active_webview.as_deref() == Some(panel_id) {
            self.active_webview = None;
            self.focus = FocusArea::Editor;
        }
        if let Some(host) = self.exthost.clone() {
            host.dispose_webview(panel_id);
        }
        cx.notify();
    }

    /// Send `didOpen`/`didChange` for changed documents and refresh the active
    /// editor snapshot. Cheap when nothing changed (the common per-frame case).
    pub(super) fn sync_exthost_documents(&mut self) {
        if !self.exthost_ready {
            return;
        }
        let Some(host) = self.exthost.clone() else {
            return;
        };
        let present: std::collections::HashSet<PathBuf> = self
            .docs
            .iter()
            .filter_map(|open| open.doc.path.clone())
            .collect();
        let closed: Vec<PathBuf> = self
            .ext_open_docs
            .keys()
            .filter(|path| !present.contains(*path))
            .cloned()
            .collect();
        for path in closed {
            host.did_close(path.clone());
            self.ext_open_docs.remove(&path);
        }
        for open in &self.docs {
            let Some(path) = open.doc.path.clone() else {
                continue;
            };
            let version = open.doc.version;
            let previous = match self.ext_open_docs.get(&path) {
                Some(&latest) if latest == version => continue,
                Some(&latest) => Some(latest),
                None => None,
            };
            let lang = open
                .doc
                .language
                .lsp_id()
                .unwrap_or("plaintext")
                .to_string();
            let ver = version as i64;
            if let Some(previous) = previous {
                let changes = open.doc.changes();
                let contiguous = version.wrapping_sub(previous) == changes.len() as u64
                    && !changes.is_empty();
                if contiguous {
                    let ext_changes: Vec<ExtTextChange> = changes
                        .iter()
                        .map(|ch| ExtTextChange {
                            start: ExtPosition {
                                line: ch.start.line as u32,
                                character: ch.start_utf16,
                            },
                            end: ExtPosition {
                                line: ch.end.line as u32,
                                character: ch.end_utf16,
                            },
                            text: ch.inserted.clone(),
                        })
                        .collect();
                    host.did_change_incremental(path.clone(), ext_changes, ver);
                } else {
                    host.did_change(path.clone(), open.doc.text(), ver);
                }
            } else {
                host.did_open(path.clone(), lang, open.doc.text(), ver);
            }
            self.ext_open_docs.insert(path, version);
        }
        // The active editor snapshot only needs to be pushed when the active
        // path changes (or on first sync). Edits already update the host's
        // copy through didChange above, and the host fires active-editor
        // changes itself when that document is active.
        let snapshot = self.active.and_then(|idx| {
            let open = self.docs.get(idx)?;
            let path = open.doc.path.clone()?;
            Some((
                path,
                open.doc
                    .language
                    .lsp_id()
                    .unwrap_or("plaintext")
                    .to_string(),
                open.doc.version as i64,
                Self::ext_selection_of(&open.doc),
            ))
        });
        match snapshot {
            Some((path, lang, version, selection)) => {
                if self.ext_active.as_deref() != Some(path.as_path())
                    || self.ext_active_selection != Some(selection)
                {
                    host.set_active_editor(Some(
                        ActiveEditorSnapshot::new(path.clone(), lang, "")
                            .with_version(version)
                            .with_selection(selection),
                    ));
                    self.ext_active = Some(path);
                    self.ext_active_selection = Some(selection);
                }
            }
            None => {
                if self.ext_active.take().is_some() {
                    host.set_active_editor(None);
                }
                self.ext_active_selection = None;
            }
        }
        self.sync_exthost_debug();
    }

    fn ext_position_of(doc: &TextDocument, pos: Position) -> ExtPosition {
        let line_idx = pos.line.min(doc.line_count().saturating_sub(1));
        let line = doc.line(line_idx);
        let col = pos.col.min(line.chars().count());
        ExtPosition::new(line_idx as u32, utf16_col(&line, col))
    }

    fn ext_selection_of(doc: &TextDocument) -> ExtSelection {
        let selection = doc.selection;
        ExtSelection::new(
            Self::ext_position_of(doc, selection.anchor),
            Self::ext_position_of(doc, selection.cursor),
        )
    }

    fn doc_position_from_ext(doc: &TextDocument, pos: ExtPosition) -> Position {
        let line_idx = (pos.line as usize).min(doc.line_count().saturating_sub(1));
        let line = doc.line(line_idx);
        let col = char_col_from_utf16(&line, pos.character);
        Position::new(line_idx, col)
    }

    fn ext_resolved_path(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(root) = self.workspace.root.as_ref() {
            root.join(path)
        } else {
            path.to_path_buf()
        }
    }

    fn ext_doc_index(&self, path: &Path) -> Option<usize> {
        let key = Self::diag_key(path);
        self.docs.iter().position(|o| {
            o.doc
                .path
                .as_ref()
                .is_some_and(|p| Self::diag_key(p) == key)
        })
    }

    fn save_ext_document_direct(&mut self, idx: usize) -> Result<(), String> {
        let path = self
            .docs
            .get(idx)
            .and_then(|o| o.doc.path.clone())
            .ok_or_else(|| "document is not open".to_string())?;
        self.docs[idx]
            .doc
            .save()
            .map_err(|e| format!("failed to save {}: {e}", path.display()))?;
        self.status_message = Some(format!("Saved {}", self.docs[idx].doc.name()));
        self.on_saved_path(&path);
        self.lsp_did_save(&path);
        self.exthost_did_save(&path);
        self.schedule_session_save();
        Ok(())
    }

    /// Complete queued extension clipboard operations. Called from `render`
    /// because only the Window owns clipboard access.
    pub(super) fn flush_ext_clipboard(&mut self, window: &mut Window) {
        if self.ext_clipboard.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.ext_clipboard);
        let Some(host) = self.exthost.clone() else {
            return;
        };
        for op in pending {
            match op {
                ExtClipboardOp::Write(request_id, text) => {
                    window.write_clipboard(&text);
                    host.ack_request(request_id, true, None);
                }
                ExtClipboardOp::Read(request_id) => {
                    let text = window.read_clipboard().unwrap_or_default();
                    host.ack_request_value(request_id, true, None, Value::String(text));
                }
            }
        }
    }

    // ---- debug bridge -------------------------------------------------------

    fn current_ext_debug_session(&self) -> Option<ExtDebugSession> {
        if !self.debug.is_active() {
            return None;
        }
        let config = self
            .debug
            .active_config
            .as_ref()
            .or_else(|| self.debug.config());
        let name = self
            .debug
            .session_name
            .clone()
            .or_else(|| config.map(|c| c.name.clone()))?;
        let debug_type = self
            .debug
            .session_type
            .clone()
            .or_else(|| config.map(|c| c.kind.clone()))
            .unwrap_or_default();
        Some(ExtDebugSession {
            id: format!("bucode-debug-{}", self.debug.session_generation()),
            debug_type,
            name,
            configuration: config.map(|c| c.raw.clone()).unwrap_or(Value::Null),
            workspace_folder: self.workspace.root.clone(),
        })
    }

    fn current_ext_debug_breakpoints(&self) -> Vec<ExtDebugBreakpoint> {
        let mut list: Vec<ExtDebugBreakpoint> = self
            .debug
            .breakpoints
            .all()
            .into_iter()
            .map(|bp| ExtDebugBreakpoint {
                id: match bp.column {
                    Some(column) => format!(
                        "{}:{}:{}",
                        bp.path.to_string_lossy(),
                        bp.line,
                        column
                    ),
                    None => format!("{}:{}", bp.path.to_string_lossy(), bp.line),
                },
                path: bp.path,
                line: bp.line,
                column: bp.column,
                function_name: None,
                enabled: bp.enabled,
                verified: bp.verified,
                condition: bp.condition,
                hit_condition: bp.hit_condition,
                log_message: bp.log_message,
            })
            .collect();
        list.extend(self.debug.function_breakpoints.iter().map(|bp| {
            ExtDebugBreakpoint {
                id: format!("function:{}", bp.name),
                path: PathBuf::new(),
                line: 0,
                column: None,
                function_name: Some(bp.name.clone()),
                enabled: bp.enabled,
                verified: bp.verified,
                condition: bp.condition.clone(),
                hit_condition: bp.hit_condition.clone(),
                log_message: None,
            }
        }));
        list
    }

    /// Send the active debug session and breakpoint snapshot to the extension
    /// host when either changed. Called per render and after bridge requests.
    pub(super) fn sync_exthost_debug(&mut self) {
        if !self.exthost_ready {
            return;
        }
        let Some(host) = self.exthost.clone() else {
            return;
        };
        let active_session = self.current_ext_debug_session();
        let breakpoints = self.current_ext_debug_breakpoints();
        let session_value = serde_json::to_value(&active_session).unwrap_or(Value::Null);
        let breakpoints_value = serde_json::to_value(&breakpoints).unwrap_or(Value::Null);
        if self.debug.exthost_session_sent.as_ref() == Some(&session_value)
            && self.debug.exthost_breakpoints_sent.as_ref() == Some(&breakpoints_value)
        {
            return;
        }
        self.debug.exthost_session_sent = Some(session_value);
        self.debug.exthost_breakpoints_sent = Some(breakpoints_value);
        host.send(ExtHostMessage::DebugState {
            active_session,
            breakpoints,
        });
    }

    pub(crate) fn send_debug_ack(
        &self,
        request_id: i64,
        ok: bool,
        error: Option<String>,
        breakpoints: Option<Vec<ExtDebugBreakpoint>>,
    ) {
        if let Some(host) = &self.exthost {
            host.send(ExtHostMessage::AckDebug {
                id: request_id,
                ok,
                error,
                breakpoints,
            });
        }
    }

    fn handle_ext_debug_start(
        &mut self,
        name: Option<String>,
        configuration: Option<Value>,
        cx: &mut Context<Self>,
    ) -> Result<Option<bool>, String> {
        self.refresh_launch_configs();
        let name = name
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty());
        // A configuration object produced by debug configuration providers (or
        // passed directly by an extension) takes precedence over launch.json
        // entries with the same name.
        let config_from_obj = if let Some(Value::Object(map)) = configuration.as_ref() {
            if map.contains_key("type") || map.contains_key("configurations") {
                let mut raw_map = map.clone();
                if !raw_map.contains_key("request") {
                    raw_map.insert("request".into(), Value::String("launch".into()));
                }
                if !raw_map.contains_key("name") {
                    raw_map.insert("name".into(), Value::String("Adapter Session".into()));
                }
                Some(
                    parse_configuration_value(&Value::Object(raw_map), None)
                        .ok_or_else(|| "startDebugging: invalid configuration".to_string())?,
                )
            } else {
                None
            }
        } else {
            None
        };
        let target_name = name
            .or_else(|| config_from_obj.as_ref().map(|config| config.name.clone()))
            .or_else(|| {
                configuration
                    .as_ref()
                    .and_then(|cfg| cfg.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
            });
        let Some(target_name) = target_name else {
            return Err("startDebugging: configuration is missing a name".into());
        };
        let idx = if let Some(config) = config_from_obj {
            if let Some(pos) = self
                .debug
                .configs
                .iter()
                .position(|existing| existing.name == config.name)
            {
                self.debug.configs[pos] = config;
                pos
            } else {
                self.debug.configs.push(config);
                self.debug.configs.len() - 1
            }
        } else if let Some(pos) = self
            .debug
            .configs
            .iter()
            .position(|config| config.name == target_name)
        {
            pos
        } else if configuration.as_ref().is_some_and(|value| value.is_object()) {
            return Err(format!(
                "startDebugging: configuration '{target_name}' is missing a type"
            ));
        } else {
            return Err(format!(
                "startDebugging: no launch configuration named '{target_name}'"
            ));
        };
        self.debug.selected = idx;
        if self.debug.is_paused() {
            self.debug_continue(cx);
        } else if !self.debug.is_active() {
            if let Some(config) = self.debug.config().cloned() {
                self.debug_begin_extension_resolved(config, false, cx);
            }
        }
        if self.debug.is_active() {
            Ok(Some(true))
        } else if self.debug.pending_descriptor.is_some() {
            Ok(None)
        } else {
            Ok(Some(false))
        }
    }

    fn handle_ext_debug_stop(
        &mut self,
        session_id: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if let Some(requested) = session_id.as_deref().map(str::trim).filter(|id| !id.is_empty()) {
            if let Some(current) = self.current_ext_debug_session() {
                if current.id != requested {
                    return Ok(());
                }
            }
        }
        self.debug_stop(cx);
        Ok(())
    }

    fn ext_function_breakpoint_name(bp: &ExtDebugBreakpoint) -> Option<&str> {
        bp.function_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .or_else(|| bp.id.strip_prefix("function:").map(str::trim))
    }

    fn handle_ext_debug_add_breakpoints(
        &mut self,
        breakpoints: &[ExtDebugBreakpoint],
        cx: &mut Context<Self>,
    ) -> Result<Vec<ExtDebugBreakpoint>, String> {
        for bp in breakpoints {
            if bp.function_name.is_some() {
                if Self::ext_function_breakpoint_name(bp).is_none() {
                    return Err(
                        "addBreakpoints: function breakpoint is missing a function name".into(),
                    );
                }
            } else if bp.path.as_os_str().is_empty() {
                return Err("addBreakpoints: breakpoint is missing a file path".into());
            }
        }
        let mut affected = std::collections::BTreeSet::new();
        for bp in breakpoints {
            if let Some(name) = bp.function_name.as_ref() {
                self.debug_ext_upsert_function_breakpoint(
                    name,
                    bp.enabled,
                    bp.condition.clone(),
                    bp.hit_condition.clone(),
                )?;
                continue;
            }
            let path = normalize_debug_path(&bp.path);
            let line = bp.line;
            let column = bp.column;
            if self
                .debug
                .breakpoints
                .state_for_at(&path, line, column)
                .is_none()
            {
                self.debug.breakpoints.add_at(&path, line, column);
            }
            self.debug
                .breakpoints
                .set_enabled_at(&path, line, column, bp.enabled);
            self.debug.breakpoints.set_metadata_at(
                &path,
                line,
                column,
                bp.condition.clone(),
                bp.hit_condition.clone(),
                bp.log_message.clone(),
            );
            affected.insert(path);
        }
        if self.debug.is_active() && self.debug.breakpoints_ready() {
            for path in affected {
                self.debug_send_breakpoints_for(&path);
            }
        }
        if !breakpoints.is_empty() {
            self.status_message = Some(format!(
                "Extension added {} breakpoint(s)",
                breakpoints.len()
            ));
            self.schedule_session_save();
            cx.notify();
        }
        Ok(self.current_ext_debug_breakpoints())
    }

    fn handle_ext_debug_remove_breakpoints(
        &mut self,
        breakpoints: &[ExtDebugBreakpoint],
        cx: &mut Context<Self>,
    ) -> Result<Vec<ExtDebugBreakpoint>, String> {
        for bp in breakpoints {
            if bp.function_name.is_some() || bp.id.starts_with("function:") {
                if Self::ext_function_breakpoint_name(bp).is_none() {
                    return Err(
                        "removeBreakpoints: function breakpoint is missing a function name"
                            .into(),
                    );
                }
            } else if bp.path.as_os_str().is_empty() {
                return Err("removeBreakpoints: breakpoint is missing a file path".into());
            }
        }
        let mut affected = std::collections::BTreeSet::new();
        for bp in breakpoints {
            if bp.function_name.is_some() || bp.id.starts_with("function:") {
                if let Some(name) = Self::ext_function_breakpoint_name(bp) {
                    self.debug_ext_remove_function_breakpoint(name);
                }
                continue;
            }
            if self
                .debug
                .breakpoints
                .remove_at(&bp.path, bp.line, bp.column)
            {
                affected.insert(normalize_debug_path(&bp.path));
            }
        }
        if self.debug.is_active() && self.debug.breakpoints_ready() {
            for path in affected {
                self.debug_send_breakpoints_for(&path);
            }
        }
        if !breakpoints.is_empty() {
            self.status_message = Some(format!(
                "Extension removed {} breakpoint(s)",
                breakpoints.len()
            ));
            self.schedule_session_save();
            cx.notify();
        }
        Ok(self.current_ext_debug_breakpoints())
    }

    pub(super) fn exthost_did_save(&self, path: &Path) {
        if !self.exthost_ready {
            return;
        }
        if let Some(host) = &self.exthost {
            host.did_save(path.to_path_buf());
        }
    }

    /// Ask extension language providers for `kind` and remember `tag` so the
    /// response flows through the shared LSP response handlers.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_ext_language_request(
        &mut self,
        kind: &str,
        path: &Path,
        language_id: &str,
        line: u32,
        character: u32,
        end: Option<(u32, u32)>,
        context: Value,
        tag: crate::services::lsp::LspRequestTag,
    ) -> bool {
        if !self.exthost_ready {
            return false;
        }
        let Some(host) = self.exthost.clone() else {
            return false;
        };
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        if host.request_language(
            request_id,
            kind,
            path.to_path_buf(),
            language_id,
            line,
            character,
            end,
            context,
        ) {
            self.ext_lang_pending.insert(request_id, tag);
            true
        } else {
            false
        }
    }

    fn inline_activity_snapshot(&self) -> InlineActivitySnapshot {
        let open = self.active.and_then(|idx| self.docs.get(idx));
        InlineActivitySnapshot {
            active: self.active,
            editor_focus: self.focus == FocusArea::Editor,
            path: open.and_then(|o| o.doc.path.clone()),
            version: open.map(|o| o.doc.version),
            cursor: open.map(|o| o.doc.cursor()),
            selection: open.and_then(|o| o.doc.selected_range()),
        }
    }

    fn inline_target(&self) -> Option<(usize, PathBuf, String, Position, u64)> {
        let idx = self.active?;
        let open = self.docs.get(idx)?;
        let path = open.doc.path.clone()?;
        let language_id = open
            .doc
            .language
            .lsp_id()
            .unwrap_or("plaintext")
            .to_string();
        Some((idx, path, language_id, open.doc.cursor(), open.doc.version))
    }

    pub(super) fn invalidate_inline_completion(&mut self) {
        self.inline_generation = self.inline_generation.wrapping_add(1);
        self.inline_completion = None;
        self.ext_inline_pending.clear();
        self.inline_auto_pending = false;
    }

    /// Detect any editor activity (typing, cursor movement, tab switch) since
    /// the last frame. A change dismisses the current ghost and schedules a
    /// fresh automatic inline completion request.
    pub(super) fn sync_inline_completion_activity(&mut self) {
        let snapshot = self.inline_activity_snapshot();
        if self.inline_activity.as_ref() == Some(&snapshot) {
            return;
        }
        let was_initial = self.inline_activity.is_none();
        self.inline_activity = Some(snapshot.clone());
        if !was_initial
            || self.inline_completion.is_some()
            || !self.ext_inline_pending.is_empty()
        {
            self.invalidate_inline_completion();
        }
        if !was_initial && snapshot.editor_focus && snapshot.path.is_some() {
            self.inline_auto_pending = true;
        }
    }

    fn inline_completion_context(
        &self,
        idx: usize,
        pos: Position,
        trigger_kind: u32,
    ) -> Value {
        let mut context = serde_json::json!({ "triggerKind": trigger_kind });
        if trigger_kind == 1 {
            if let Some(completion) = &self.completion {
                if completion.pos == pos {
                    if let Some(item_idx) =
                        completion.filtered.get(completion.selected).copied()
                    {
                        if let Some(item) = completion.items.get(item_idx) {
                            if let Some(open) = self.docs.get(idx) {
                                let start_line =
                                    open.doc.line(completion.prefix_start.line).into_owned();
                                let end_line =
                                    open.doc.line(completion.pos.line).into_owned();
                                context["selectedCompletionInfo"] = serde_json::json!({
                                    "range": {
                                        "start": {
                                            "line": completion.prefix_start.line,
                                            "character": utf16_col(&start_line, completion.prefix_start.col),
                                        },
                                        "end": {
                                            "line": completion.pos.line,
                                            "character": utf16_col(&end_line, completion.pos.col),
                                        },
                                    },
                                    "text": item.label,
                                });
                            }
                        }
                    }
                }
            }
        }
        context
    }

    fn send_inline_completion_request(
        &mut self,
        idx: usize,
        path: PathBuf,
        language_id: String,
        pos: Position,
        version: u64,
        trigger_kind: u32,
    ) {
        if !self.exthost_ready {
            return;
        }
        let Some(host) = self.exthost.clone() else {
            return;
        };
        let line_text = self
            .docs
            .get(idx)
            .map(|o| o.doc.line(pos.line).into_owned())
            .unwrap_or_default();
        let character = utf16_col(&line_text, pos.col);
        let context = self.inline_completion_context(idx, pos, trigger_kind);
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        let generation = self.inline_generation;
        if host.request_language(
            request_id,
            "inlineCompletion",
            path.clone(),
            &language_id,
            pos.line as u32,
            character,
            None,
            context,
        ) {
            self.ext_inline_pending.insert(
                request_id,
                ExtInlinePending {
                    generation,
                    path,
                    pos,
                    version,
                },
            );
        }
    }

    /// Send the deferred automatic request after documents have been synced to
    /// the extension host for this frame.
    pub(super) fn flush_inline_completion_request(&mut self) {
        if !self.inline_auto_pending {
            return;
        }
        if !self.exthost_ready || self.exthost.is_none() {
            return;
        }
        let Some((idx, path, language_id, pos, version)) = self.inline_target() else {
            self.inline_auto_pending = false;
            return;
        };
        self.inline_auto_pending = false;
        self.send_inline_completion_request(idx, path, language_id, pos, version, 1);
    }

    /// Explicit `editor.action.inlineSuggest.trigger` command: sync immediately
    /// and request with `InlineCompletionTriggerKind.Invoke` (0).
    pub(super) fn trigger_inline_completion(&mut self, cx: &mut Context<Self>) {
        if !self.exthost_ready || self.exthost.is_none() {
            self.status_message = Some("No extension host inline completion provider".into());
            cx.notify();
            return;
        }
        self.sync_exthost_documents();
        self.inline_activity = Some(self.inline_activity_snapshot());
        self.invalidate_inline_completion();
        let Some((idx, path, language_id, pos, version)) = self.inline_target() else {
            return;
        };
        self.send_inline_completion_request(idx, path, language_id, pos, version, 0);
        cx.notify();
    }

    fn parse_inline_range(value: &Value, doc: &TextDocument) -> Option<(Position, Position)> {
        let parse_pos = |pos: &Value| -> Option<Position> {
            let line = pos.get("line")?.as_u64()? as usize;
            let character = pos.get("character")?.as_u64()? as usize;
            let line = line.min(doc.line_count().saturating_sub(1));
            let line_text = doc.line(line);
            let col = char_col_from_utf16(&line_text, character as u32);
            Some(Position::new(line, col))
        };
        Some((
            parse_pos(value.get("start")?)?,
            parse_pos(value.get("end")?)?,
        ))
    }

    fn parse_inline_completion_items(
        result: &Value,
        doc: &TextDocument,
    ) -> Vec<InlineCompletionItemState> {
        let Some(items) = result.as_array() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for raw in items {
            let Some(insert_text) = raw.get("insertText").and_then(|v| v.as_str()) else {
                continue;
            };
            let filter_text = raw
                .get("filterText")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let range = raw
                .get("range")
                .and_then(|r| Self::parse_inline_range(r, doc));
            let snippet = raw
                .get("snippet")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let command = raw.get("command").and_then(|cmd| {
                let name = cmd.get("command")?.as_str()?.to_string();
                let title = cmd
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let arguments = cmd
                    .get("arguments")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                Some(InlineCompletionCommand {
                    command: name,
                    title,
                    arguments,
                })
            });
            out.push(InlineCompletionItemState {
                insert_text: insert_text.to_string(),
                filter_text,
                range,
                snippet,
                command,
            });
        }
        out
    }

    fn on_inline_completion_response(
        &mut self,
        pending: ExtInlinePending,
        matched: bool,
        ok: bool,
        result: Value,
        error: Option<String>,
    ) {
        if pending.generation != self.inline_generation {
            return;
        }
        let Some(idx) = self.active else {
            return;
        };
        let valid_doc = self.docs.get(idx).is_some_and(|open| {
            open.doc.version == pending.version
                && open.doc.cursor() == pending.pos
                && open
                    .doc
                    .path
                    .as_ref()
                    .is_some_and(|p| Self::diag_key(p) == Self::diag_key(&pending.path))
        });
        if !valid_doc {
            return;
        }
        if !ok {
            let message =
                error.unwrap_or_else(|| "extension inlineCompletion request failed".into());
            self.status_message = Some("Inline completion request failed".into());
            self.push_output(format!("[inline completion] {message}"));
            self.inline_completion = None;
            return;
        }
        if !matched {
            self.inline_completion = None;
            return;
        }
        let items = {
            let doc = &self.docs[idx].doc;
            Self::parse_inline_completion_items(&result, doc)
        };
        if items.is_empty() {
            self.inline_completion = None;
            return;
        }
        self.inline_completion = Some(InlineCompletionState {
            items,
            selected: 0,
            pos: pending.pos,
            path: pending.path,
            version: pending.version,
        });
    }

    pub(super) fn accept_inline_completion(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(state) = self.inline_completion.clone() else {
            return false;
        };
        let Some(idx) = self.active else {
            self.invalidate_inline_completion();
            return false;
        };
        let valid_doc = self.docs.get(idx).is_some_and(|open| {
            open.doc.version == state.version
                && open.doc.cursor() == state.pos
                && open
                    .doc
                    .path
                    .as_ref()
                    .is_some_and(|p| Self::diag_key(p) == Self::diag_key(&state.path))
        });
        if !valid_doc {
            self.invalidate_inline_completion();
            return false;
        }
        let Some(item) = state.items.get(state.selected).cloned() else {
            self.invalidate_inline_completion();
            return false;
        };
        let text = if item.snippet {
            expand_snippet(&item.insert_text)
        } else {
            item.insert_text.clone()
        };
        let cursor = self.docs[idx].doc.cursor();
        let (start, end) = match item.range {
            Some((start, end)) => (
                self.docs[idx].doc.clamp_pos(start),
                self.docs[idx].doc.clamp_pos(end),
            ),
            None => (cursor, cursor),
        };
        self.docs[idx].doc.apply_edit(start, end, &text);
        self.inline_generation = self.inline_generation.wrapping_add(1);
        self.inline_completion = None;
        self.ext_inline_pending.clear();
        self.inline_auto_pending = false;
        self.ensure_cursor_visible();
        self.inline_activity = Some(self.inline_activity_snapshot());
        if let Some(command) = item.command {
            self.sync_exthost_documents();
            self.run_extension_command_with_args(&command.command, command.arguments, cx);
        }
        cx.notify();
        true
    }

    pub(super) fn reject_inline_completion(&mut self) -> bool {
        if self.inline_completion.is_none() {
            return false;
        }
        self.invalidate_inline_completion();
        true
    }

    pub(super) fn cycle_inline_completion(&mut self, delta: isize) -> bool {
        let Some(state) = self.inline_completion.as_mut() else {
            return false;
        };
        if state.items.len() > 1 {
            let len = state.items.len() as isize;
            state.selected =
                ((state.selected as isize + delta).rem_euclid(len)) as usize;
        } else {
            return false;
        }
        true
    }

    pub(super) fn run_extension_command(&mut self, command: &str, cx: &mut Context<Self>) {
        self.run_extension_command_with_args(command, Vec::new(), cx);
    }

    /// Request an extension command and return its request id so the caller
    /// can consume the `CommandResult` value (used by launch `command` inputs).
    pub(super) fn request_extension_command_value(
        &mut self,
        command: &str,
        args: Vec<Value>,
    ) -> Option<i64> {
        if !self.exthost_ready {
            return None;
        }
        let host = self.exthost.clone()?;
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        if host.execute_command_with_args(command, args, request_id) {
            Some(request_id)
        } else {
            None
        }
    }

    pub(super) fn run_extension_command_with_args(
        &mut self,
        command: &str,
        args: Vec<Value>,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.exthost.clone() else {
            self.status_message = Some("Extension host is not running".into());
            return;
        };
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        if host.execute_command_with_args(command, args, request_id) {
            self.status_message = Some(format!("Running extension command: {command}"));
        } else {
            self.status_message = Some("Extension host is not running".into());
        }
        cx.notify();
    }

    fn apply_ext_workspace_edit(
        &mut self,
        edits: &[ExtWorkspaceTextEdit],
        file_operations: &[ExtFileOperation],
    ) -> Result<(), String> {
        for op in file_operations {
            match op {
                ExtFileOperation::Create {
                    path,
                    overwrite,
                    ignore_if_exists,
                } => {
                    let target = self.ext_resolved_path(path);
                    if target.exists() {
                        if *ignore_if_exists {
                            continue;
                        }
                        if !*overwrite {
                            return Err(format!("file already exists: {}", target.display()));
                        }
                        if target.is_dir() {
                            return Err(format!(
                                "cannot create file over directory: {}",
                                target.display()
                            ));
                        }
                    }
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            format!("failed to create {}: {e}", parent.display())
                        })?;
                    }
                    std::fs::write(&target, "")
                        .map_err(|e| format!("failed to create {}: {e}", target.display()))?;
                }
                ExtFileOperation::Delete {
                    path,
                    recursive,
                    ignore_if_not_exists,
                } => {
                    let target = self.ext_resolved_path(path);
                    if !target.exists() {
                        if *ignore_if_not_exists {
                            continue;
                        }
                        return Err(format!("file not found: {}", target.display()));
                    }
                    let result = if target.is_dir() {
                        if *recursive {
                            std::fs::remove_dir_all(&target)
                        } else {
                            std::fs::remove_dir(&target)
                        }
                    } else {
                        std::fs::remove_file(&target)
                    };
                    result.map_err(|e| format!("failed to delete {}: {e}", target.display()))?;
                }
                ExtFileOperation::Rename {
                    old_path,
                    new_path,
                    overwrite,
                } => {
                    let old_target = self.ext_resolved_path(old_path);
                    let new_target = self.ext_resolved_path(new_path);
                    if !old_target.exists() {
                        return Err(format!("file not found: {}", old_target.display()));
                    }
                    if new_target.exists() {
                        if !*overwrite {
                            return Err(format!(
                                "destination already exists: {}",
                                new_target.display()
                            ));
                        }
                        if new_target.is_dir() {
                            std::fs::remove_dir_all(&new_target)
                        } else {
                            std::fs::remove_file(&new_target)
                        }
                        .map_err(|e| {
                            format!("failed to replace {}: {e}", new_target.display())
                        })?;
                    }
                    if let Some(parent) = new_target.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            format!("failed to create {}: {e}", parent.display())
                        })?;
                    }
                    std::fs::rename(&old_target, &new_target).map_err(|e| {
                        format!(
                            "failed to rename {} to {}: {e}",
                            old_target.display(),
                            new_target.display()
                        )
                    })?;
                }
            }
        }

        let mut groups: Vec<(PathBuf, Vec<ExtWorkspaceTextEdit>)> = Vec::new();
        for edit in edits {
            let path = self.ext_resolved_path(&edit.path);
            let key = Self::diag_key(&path);
            if let Some((_, list)) = groups
                .iter_mut()
                .find(|(existing, _)| Self::diag_key(existing) == key)
            {
                list.push(edit.clone());
            } else {
                groups.push((path, vec![edit.clone()]));
            }
        }
        for (path, list) in groups {
            if let Some(idx) = self.ext_doc_index(&path) {
                Self::apply_ext_text_edits_to_doc(&mut self.docs[idx].doc, &list);
                continue;
            }
            let bytes = std::fs::read(&path)
                .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let mut doc = TextDocument::from_text(Some(path.clone()), &text);
            Self::apply_ext_text_edits_to_doc(&mut doc, &list);
            std::fs::write(&path, doc.text())
                .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
        }
        Ok(())
    }

    fn apply_ext_text_edits_to_doc(doc: &mut TextDocument, edits: &[ExtWorkspaceTextEdit]) {
        let line_count = doc.line_count();
        let mut converted: Vec<(Position, Position, String)> = Vec::with_capacity(edits.len());
        for edit in edits {
            let sl = (edit.start.line as usize).min(line_count.saturating_sub(1));
            let el = (edit.end.line as usize).min(line_count.saturating_sub(1));
            let start_line = doc.line(sl).into_owned();
            let end_line = doc.line(el).into_owned();
            let sc = char_col_from_utf16(&start_line, edit.start.character);
            let ec = char_col_from_utf16(&end_line, edit.end.character);
            converted.push((
                Position::new(sl, sc),
                Position::new(el, ec),
                edit.text.clone(),
            ));
        }
        converted.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        for (start, end, text) in converted {
            doc.apply_edit(start, end, &text);
        }
    }

    fn apply_extension_edits(&mut self, path: &Path, edits: &[ExtEdit]) -> bool {
        let key = Self::diag_key(path);
        let Some(idx) = self.docs.iter().position(|o| {
            o.doc
                .path
                .as_ref()
                .is_some_and(|p| Self::diag_key(p) == key)
        }) else {
            return false;
        };
        let line_count = self.docs[idx].doc.line_count();
        let mut converted: Vec<(Position, Position, String)> = Vec::with_capacity(edits.len());
        {
            let doc = &self.docs[idx].doc;
            for edit in edits {
                let sl = (edit.start.line as usize).min(line_count.saturating_sub(1));
                let el = (edit.end.line as usize).min(line_count.saturating_sub(1));
                let start_line = doc.line(sl).into_owned();
                let end_line = doc.line(el).into_owned();
                let sc = char_col_from_utf16(&start_line, edit.start.character);
                let ec = char_col_from_utf16(&end_line, edit.end.character);
                converted.push((
                    Position::new(sl, sc),
                    Position::new(el, ec),
                    edit.text.clone(),
                ));
            }
        }
        converted.sort_by(|a, b| b.0.cmp(&a.0));
        for (start, end, text) in converted {
            self.docs[idx].doc.apply_edit(start, end, &text);
        }
        true
    }

    fn insert_extension_snippet(&mut self, path: &Path, snippet: &str) -> bool {
        let key = Self::diag_key(path);
        let Some(idx) = self.docs.iter().position(|o| {
            o.doc
                .path
                .as_ref()
                .is_some_and(|p| Self::diag_key(p) == key)
        }) else {
            return false;
        };
        let file_path = self.docs[idx].doc.path.clone();
        self.docs[idx]
            .doc
            .insert_snippet(snippet, file_path.as_deref())
    }

    pub(super) fn request_ext_language(
        &mut self,
        kind: &str,
        path: &Path,
        pos: Option<Position>,
        pending: ExtLanguagePending,
    ) -> bool {
        self.request_ext_language_in_range(kind, path, pos, None, pending)
    }

    /// Like `request_ext_language`, but forwards a provider-specific JSON
    /// context (e.g. signature help trigger kind/character) to the host.
    pub(super) fn request_ext_language_with_context(
        &mut self,
        kind: &str,
        path: &Path,
        pos: Option<Position>,
        context: Value,
        pending: ExtLanguagePending,
    ) -> bool {
        if !self.exthost_ready {
            return false;
        }
        let Some(host) = self.exthost.clone() else {
            return false;
        };
        let key = Self::diag_key(path);
        let Some(open) = self.docs.iter().find(|o| {
            o.doc
                .path
                .as_ref()
                .is_some_and(|p| Self::diag_key(p) == key)
        }) else {
            return false;
        };
        let language_id = open.doc.language.lsp_id().unwrap_or("plaintext");
        let (line, character) = match pos {
            Some(p) => {
                let text = open.doc.line(p.line).into_owned();
                (p.line as u32, utf16_col(&text, p.col))
            }
            None => (0, 0),
        };
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        if host.request_language(
            request_id,
            kind,
            key.clone(),
            language_id,
            line,
            character,
            None,
            context,
        ) {
            self.ext_language_pending.insert(request_id, pending);
            true
        } else {
            false
        }
    }

    pub(super) fn request_ext_language_in_range(
        &mut self,
        kind: &str,
        path: &Path,
        pos: Option<Position>,
        range: Option<(Position, Position)>,
        pending: ExtLanguagePending,
    ) -> bool {
        if !self.exthost_ready {
            return false;
        }
        let Some(host) = self.exthost.clone() else {
            return false;
        };
        let key = Self::diag_key(path);
        let Some(open) = self.docs.iter().find(|o| {
            o.doc
                .path
                .as_ref()
                .is_some_and(|p| Self::diag_key(p) == key)
        }) else {
            return false;
        };
        let language_id = open.doc.language.lsp_id().unwrap_or("plaintext");
        let version = open.doc.version as i64;
        let ext_pos = pos.map(|p| {
            let line = open.doc.line(p.line).into_owned();
            ExtPosition::new(p.line as u32, utf16_col(&line, p.col))
        });
        let ext_range = range.map(|(start, end)| {
            let start_line = open.doc.line(start.line).into_owned();
            let end_line = open.doc.line(end.line).into_owned();
            ExtRange {
                start: ExtPosition::new(start.line as u32, utf16_col(&start_line, start.col)),
                end: ExtPosition::new(end.line as u32, utf16_col(&end_line, end.col)),
            }
        });
        self.ext_request_counter += 1;
        let request_id = self.ext_request_counter;
        if host.request_language_in_range(
            request_id,
            kind,
            &key,
            language_id,
            version,
            ext_pos,
            ext_range,
        ) {
            self.ext_language_pending.insert(request_id, pending);
            true
        } else {
            false
        }
    }

    fn toggle_extension_global(&mut self, id: &str, cx: &mut Context<Self>) {
        self.ext_menu = None;
        self.extension_state.toggle_global(id);
        if let Err(err) = self.extension_state.save_global(&self.config_dir) {
            self.status_message = Some(format!("Cannot save extension state: {err}"));
            return;
        }
        if let Some(root) = self.workspace.root.clone() {
            let _ = self.extension_state.save_workspace(&root);
        }
        let state = if self.extension_state.is_disabled(id) {
            "disabled globally"
        } else {
            "enabled globally"
        };
        self.status_message = Some(format!("{id}: {state}"));
        self.reset_exthost_for_workspace();
        cx.notify();
    }

    fn toggle_extension_workspace(&mut self, id: &str, cx: &mut Context<Self>) {
        self.ext_menu = None;
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Open a folder to use workspace extension overrides".into());
            return;
        };
        self.extension_state.toggle_workspace(id);
        if let Err(err) = self.extension_state.save_workspace(&root) {
            self.status_message = Some(format!("Cannot save extension state: {err}"));
            return;
        }
        let state = if self.extension_state.is_disabled(id) {
            "disabled for workspace"
        } else {
            "enabled for workspace"
        };
        self.status_message = Some(format!("{id}: {state}"));
        self.reset_exthost_for_workspace();
        cx.notify();
    }

    pub(super) fn extensions_search_key(
        &mut self,
        e: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = e.keystroke.key.as_str();
        let mods = e.keystroke.modifiers;
        let mut changed = false;
        match key {
            "Escape" => {
                if !self.ext_search_query.is_empty() {
                    self.ext_search_query.clear();
                    changed = true;
                } else {
                    self.focus = FocusArea::Editor;
                }
            }
            "Return" | "KP_Enter" => {
                if !self.ext_search_query.trim().is_empty() {
                    self.on_ext_search_changed(cx);
                }
            }
            "BackSpace" => {
                if mods.control || mods.alt {
                    super::delete_word_backward(&mut self.ext_search_query);
                } else {
                    self.ext_search_query.pop();
                }
                changed = true;
            }
            "Delete" if mods.control => {
                super::delete_word_forward(&mut self.ext_search_query);
                changed = true;
            }
            "space" => {
                if !mods.control && !mods.alt {
                    self.ext_search_query.push(' ');
                    changed = true;
                }
            }
            _ => {
                if !mods.control && !mods.alt {
                    if let Some(ch) = e.keystroke.key_char.as_deref() {
                        if !ch.is_empty() && ch.chars().all(|c| !c.is_control()) {
                            self.ext_search_query.push_str(ch);
                            changed = true;
                        }
                    }
                }
            }
        }
        if changed {
            self.on_ext_search_changed(cx);
        }
        cx.notify();
    }

    fn on_ext_search_changed(&mut self, cx: &mut Context<Self>) {
        self.ext_search_generation += 1;
        let generation = self.ext_search_generation;
        let query = self.ext_search_query.trim().to_string();
        if query.is_empty() {
            self.ext_marketplace_results.clear();
            self.ext_marketplace_loading = false;
            self.ext_marketplace_error = None;
            cx.notify();
            return;
        }
        self.ext_marketplace_loading = true;
        self.ext_marketplace_error = None;
        let base = self.marketplace_base_url.clone();
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let _ = std::thread::Builder::new()
            .name("bucode-marketplace-search".into())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(90));
                let result = marketplace::search(&base, &query);
                let sender = sender.clone();
                let _ = sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        if wb.ext_search_generation != generation {
                            return;
                        }
                        wb.ext_marketplace_loading = false;
                        match result {
                            Ok(items) => {
                                wb.ext_marketplace_results = items;
                                wb.ext_marketplace_error = None;
                            }
                            Err(err) => {
                                wb.ext_marketplace_results.clear();
                                wb.ext_marketplace_error = Some(err);
                            }
                        }
                        cx.notify();
                    });
                });
            });
        cx.notify();
    }

    fn install_marketplace_result(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(ext) = self.ext_marketplace_results.get(index).cloned() else {
            return;
        };
        let id = ext.id();
        let key = id.to_ascii_lowercase();
        if self.ext_pending_installs.contains(&key) {
            return;
        }
        if let Some(installed) = self
            .extensions
            .iter()
            .find(|e| e.id.eq_ignore_ascii_case(&id))
        {
            if installed.version == ext.version {
                self.status_message =
                    Some(format!("{id} v{} is already installed", ext.version));
                cx.notify();
                return;
            }
        }
        let Some(url) = ext.download_url.clone() else {
            self.status_message = Some(format!("No download URL for {id}"));
            cx.notify();
            return;
        };
        self.ext_pending_installs.insert(key.clone());
        self.ext_install_counter += 1;
        let counter = self.ext_install_counter;
        let extensions_dir = self.config_dir.join("extensions");
        let tmp = std::env::temp_dir().join(format!(
            "bucode-vsix-download-{}-{}.vsix",
            std::process::id(),
            counter
        ));
        self.status_message = Some(format!(
            "Installing {} v{}...",
            ext.display_name, ext.version
        ));
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let display_id = id.clone();
        let _ = std::thread::Builder::new()
            .name("bucode-vsix-install".into())
            .spawn(move || {
                let result = marketplace::download_vsix(&url, &tmp)
                    .and_then(|_| vsix::install_vsix(&tmp, &extensions_dir));
                let _ = std::fs::remove_file(&tmp);
                let _ = sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        wb.on_marketplace_install_finished(&display_id, &key, result, cx);
                        cx.notify();
                    });
                });
            });
        cx.notify();
    }

    fn on_marketplace_install_finished(
        &mut self,
        id: &str,
        key: &str,
        result: Result<vsix::InstalledVsix, String>,
        cx: &mut Context<Self>,
    ) {
        self.ext_pending_installs.remove(key);
        match result {
            Ok(installed) => {
                let msg = format!("Installed {} v{}", installed.id, installed.version);
                self.status_message = Some(msg);
                self.push_output(format!(
                    "Extension installed: {} v{}",
                    installed.id, installed.version
                ));
                self.reset_exthost_for_workspace();
            }
            Err(err) => {
                self.status_message = Some(format!("Install failed for {id}: {err}"));
                self.push_output(format!("[extension] install failed for {id}: {err}"));
            }
        }
        cx.notify();
    }

    pub(crate) fn install_vsix_path(&mut self, path: &Path, cx: &mut Context<Self>) {
        let extensions_dir = self.config_dir.join("extensions");
        match vsix::install_vsix(path, &extensions_dir) {
            Ok(installed) => {
                let msg = format!(
                    "Installed {} v{} from VSIX",
                    installed.id, installed.version
                );
                self.status_message = Some(msg.clone());
                self.push_output(format!(
                    "Extension installed: {} v{} ({})",
                    installed.id,
                    installed.version,
                    installed.dir.display()
                ));
                self.reset_exthost_for_workspace();
            }
            Err(err) => {
                self.status_message = Some(format!("Install failed: {err}"));
                self.push_output(format!(
                    "[extension] VSIX install failed ({}): {err}",
                    path.display()
                ));
            }
        }
        cx.notify();
    }

    fn uninstall_extension(&mut self, id: &str, dir: &Path, cx: &mut Context<Self>) {
        let config_root = self.config_dir.join("extensions");
        let ws_root = self
            .workspace
            .root
            .as_ref()
            .map(|r| r.join(".bucode").join("extensions"));
        let owner_root = if vsix::is_removable_extension_dir(dir, &config_root) {
            Some(config_root)
        } else if let Some(ws) = ws_root
            .as_ref()
            .filter(|ws| vsix::is_removable_extension_dir(dir, ws))
        {
            Some(ws.clone())
        } else {
            None
        };
        let Some(owner_root) = owner_root else {
            self.status_message = Some(format!(
                "Cannot uninstall {id}: extension is not in a writable extensions folder"
            ));
            cx.notify();
            return;
        };
        match vsix::remove_extension_dir(dir, &owner_root) {
            Ok(()) => {
                let key = id.to_ascii_lowercase();
                self.extension_state.global_disabled.remove(&key);
                self.extension_state.workspace_disabled.remove(&key);
                self.extension_state.workspace_enabled.remove(&key);
                let _ = self.extension_state.save_global(&self.config_dir);
                if let Some(root) = self.workspace.root.clone() {
                    let _ = self.extension_state.save_workspace(&root);
                }
                self.ext_menu = None;
                self.status_message = Some(format!("Uninstalled {id}"));
                self.push_output(format!("Extension uninstalled: {id}"));
                self.reset_exthost_for_workspace();
            }
            Err(err) => {
                self.status_message = Some(format!("Uninstall failed: {err}"));
                self.push_output(format!("[extension] uninstall failed for {id}: {err}"));
            }
        }
        cx.notify();
    }

    fn render_ext_tree_nodes(
        &mut self,
        view_id: &str,
        nodes: &[super::ExtTreeItemNode],
        depth: usize,
        state: &super::ExtTreeViewState,
        cx: &mut Context<Self>,
    ) -> Vec<Div> {
        let mut rows = Vec::new();
        for node in nodes {
            let expanded = node.is_collapsible() && state.expanded.contains(&node.key);
            let pad = 8.0 + depth as f32 * 12.0;
            let mut row = div()
                .id(format!("ext-tree-item-{}-{}", view_id, node.handle))
                .class("tree-row ext-tree-row")
                .pl(px(pad));
            if node.is_collapsible() {
                let chev = if expanded {
                    "assets/icons/chevron-down.svg"
                } else {
                    "assets/icons/chevron-right.svg"
                };
                row = row.child(div().class("chevron").child(img().src(chev)));
            } else {
                row = row.child(div().class("chevron"));
            }
            if let Some(icon) = &node.icon {
                if Path::new(icon).exists() {
                    row = row.child(
                        div()
                            .class("icon ext-tree-icon")
                            .child(img().src(icon.clone())),
                    );
                } else {
                    row = row.child(div().class("ext-tree-icon-fallback").child("◆"));
                }
            } else {
                row = row.child(div().class("ext-tree-icon-fallback").child("◆"));
            }
            row = row.child(span().class("tree-label").child(node.label.clone()));
            if let Some(desc) = &node.description {
                row = row.child(span().class("ext-tree-desc").child(desc.clone()));
            }
            if let Some(tooltip) = &node.tooltip {
                row = row.title(tooltip.clone());
            }
            let view_id_owned = view_id.to_string();
            let handle = node.handle.clone();
            let key = node.key.clone();
            let collapsible = node.is_collapsible();
            let command = node.command.clone();
            row = row.on_click(cx.listener(move |this, _, _, cx| {
                if let Some((cmd, args)) = command.clone() {
                    cx.stop_propagation();
                    this.run_extension_command_with_args(&cmd, args, cx);
                } else if collapsible {
                    cx.stop_propagation();
                    this.toggle_ext_tree_node(&view_id_owned, &key, &handle, cx);
                }
            }));
            rows.push(row);
            if expanded {
                if let Some(children) = state.children.get(&node.key) {
                    rows.extend(self.render_ext_tree_nodes(
                        view_id, children, depth + 1, state, cx,
                    ));
                } else if state.pending.contains(&node.key) {
                    rows.push(
                        div()
                            .class("ext-tree-loading")
                            .pl(px(24.0 + depth as f32 * 12.0))
                            .child("Loading…"),
                    );
                }
            }
        }
        rows
    }

    pub(crate) fn render_ext_tree_view(
        &mut self,
        view_id: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        self.ensure_ext_tree_root(view_id, cx);
        let state = self
            .ext_tree
            .get(view_id)
            .cloned()
            .unwrap_or_default();
        let mut container = div()
            .id(format!("ext-tree-{view_id}"))
            .class("ext-tree");
        if let Some(error) = &state.error {
            return container.child(div().class("ext-tree-empty").child(error.clone()));
        }
        if state.roots.is_empty() {
            return container.child(
                div()
                    .class("ext-tree-empty")
                    .child(if state.requested { "No items" } else { "Loading…" }),
            );
        }
        let rows = self.render_ext_tree_nodes(view_id, &state.roots, 0, &state, cx);
        for row in rows {
            container = container.child(row);
        }
        container
    }

    fn render_ext_view_section(
        &mut self,
        view: &ViewContribution,
        cx: &mut Context<Self>,
    ) -> Div {
        let body = if view.kind == "webview" {
            self.ensure_ext_webview_view(&view.id);
            self.render_webview_view(&view.id, cx)
        } else {
            self.render_ext_tree_view(&view.id, cx)
        };
        div()
            .id(format!("ext-view-{}", view.id))
            .class("ext-view-section")
            .child(
                div()
                    .class("section-header")
                    .child(
                        div()
                            .class("chevron")
                            .child(img().src("assets/icons/chevron-down.svg")),
                    )
                    .child(view.name.clone()),
            )
            .child(body)
    }

    pub(crate) fn render_ext_explorer_views(&mut self, cx: &mut Context<Self>) -> Div {
        let views: Vec<ViewContribution> = self
            .ext_views
            .iter()
            .filter(|v| {
                v.container == "explorer" && (v.kind == "tree" || v.kind == "webview")
            })
            .cloned()
            .collect();
        let mut wrap = div().class("ext-explorer-views");
        for view in &views {
            wrap = wrap.child(self.render_ext_view_section(view, cx));
        }
        wrap
    }

    pub(crate) fn render_ext_custom_sidebar_body(&mut self, cx: &mut Context<Self>) -> Div {
        let container = self.ext_sidebar_container.clone();
        let views: Vec<ViewContribution> = self
            .ext_views
            .iter()
            .filter(|v| {
                v.container == container && (v.kind == "tree" || v.kind == "webview")
            })
            .cloned()
            .collect();
        let mut body = div()
            .id(format!("ext-container-{container}"))
            .class("sidebar-body ext-container-body");
        if views.is_empty() {
            return body.child(
                div()
                    .class("placeholder-panel")
                    .child("No views are contributed in this container."),
            );
        }
        for view in &views {
            body = body.child(self.render_ext_view_section(view, cx));
        }
        body
    }

    pub(super) fn render_extensions_body(&mut self, cx: &mut Context<Self>) -> Div {
        let mut body = div().id("extensions-scroll").class("sidebar-body");
        let focused = self.focus == FocusArea::ExtensionsSearch;
        let query = self.ext_search_query.clone();

        let mut input = span().class(if query.is_empty() {
            "search-input placeholder"
        } else {
            "search-input"
        });
        if query.is_empty() {
            input = input.child("Search Extensions in Marketplace");
        } else {
            input = input.child(query.clone());
        }
        if focused {
            input = input.child(span().class("caret").child(""));
        }
        body = body.child(
            div()
                .id("extensions-search-box")
                .class(if focused {
                    "ext-search-box focus"
                } else {
                    "ext-search-box"
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.sidebar = SidebarView::Extensions;
                        this.sidebar_visible = true;
                        this.focus = FocusArea::ExtensionsSearch;
                        cx.notify();
                    }),
                )
                .child(input),
        );
        body = body.child(
            div().class("ext-toolbar").child(
                div()
                    .id("ext-install-vsix")
                    .class("ext-toolbar-btn")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_input(InputPurpose::InstallVsix, "Install from VSIX...", "");
                        cx.notify();
                    }))
                    .child("⬇ Install from VSIX..."),
            ),
        );

        if self.exthost.is_none() {
            body = body.child(
                div()
                    .class("placeholder-panel")
                    .child("No extension host is running for this folder.")
                    .child(
                        div()
                            .class("ext-path-hint")
                            .child(format!(
                                "Install a VSIX or add VS Code-style extensions under {} or <folder>/.bucode/extensions.",
                                self.config_dir.join("extensions").display()
                            )),
                    ),
            );
        } else if self.extensions.is_empty() && query.trim().is_empty() {
            body = body.child(
                div()
                    .class("placeholder-panel")
                    .child("No extensions installed."),
            );
        }

        let query_lower = query.trim().to_ascii_lowercase();
        let matching_installed: Vec<usize> = self
            .extensions
            .iter()
            .enumerate()
            .filter(|(_, ext)| {
                if query_lower.is_empty() {
                    true
                } else {
                    format!(
                        "{} {} {} {}",
                        ext.display_name, ext.name, ext.id, ext.description
                    )
                    .to_ascii_lowercase()
                    .contains(&query_lower)
                }
            })
            .map(|(i, _)| i)
            .collect();
        if !self.extensions.is_empty() {
            let disabled_count = self
                .extensions
                .iter()
                .filter(|ext| self.extension_state.is_disabled(&ext.id))
                .count();
            let header = if query_lower.is_empty() {
                if disabled_count > 0 {
                    format!(
                        "INSTALLED ({}) · {} DISABLED",
                        self.extensions.len(),
                        disabled_count
                    )
                } else {
                    format!("INSTALLED ({})", self.extensions.len())
                }
            } else {
                format!("INSTALLED ({}) MATCHING", matching_installed.len())
            };
            body = body.child(
                div()
                    .id("ext-installed-header")
                    .class("section-header")
                    .child(header),
            );
            if matching_installed.is_empty() && !query_lower.is_empty() {
                body = body.child(
                    div()
                        .class("ext-market-state")
                        .child("No installed extensions match your search."),
                );
            }
            let config_root = self.config_dir.join("extensions");
            let ws_root = self
                .workspace
                .root
                .as_ref()
                .map(|r| r.join(".bucode").join("extensions"));
            for i in matching_installed {
                let ext = &self.extensions[i];
                let display_name = if ext.display_name.is_empty() {
                    ext.name.clone()
                } else {
                    ext.display_name.clone()
                };
                let enabled = !self.extension_state.is_disabled(&ext.id);
                let globally_disabled = self.extension_state.is_globally_disabled(&ext.id);
                let workspace_overridden = self.extension_state.is_workspace_overridden(&ext.id);
                let menu_open = self.ext_menu.as_deref() == Some(ext.id.as_str());
                let mut item = div().class("ext-item");
                let icon_el = if let Some(icon_path) = ext.icon.as_ref().filter(|p| p.exists()) {
                    div()
                        .class("ext-icon ext-icon-image")
                        .child(img().src(icon_path.to_string_lossy().into_owned()))
                } else {
                    extension_letter_icon(&display_name, &ext.id)
                };
                let description = if !ext.description.is_empty() {
                    ext.description.clone()
                } else if !enabled {
                    "Disabled".to_string()
                } else {
                    ext.id.clone()
                };
                let meta = if !enabled {
                    "Disabled".to_string()
                } else if !ext.publisher.is_empty() {
                    format!("{} · v{}", ext.publisher, ext.version)
                } else {
                    format!("v{}", ext.version)
                };
                let row = div()
                    .id(format!("ext-row-{i}"))
                    .class(if enabled {
                        "ext-row"
                    } else {
                        "ext-row ext-row-disabled"
                    })
                    .child(icon_el)
                    .child(
                        div()
                            .class("ext-info")
                            .child(div().class("ext-name").child(display_name))
                            .child(div().class("ext-desc").child(description))
                            .child(
                                div().class("ext-meta").child(if workspace_overridden {
                                    format!("{meta} · workspace")
                                } else {
                                    meta
                                }),
                            ),
                    )
                    .child(
                        div()
                            .id(format!("ext-manage-{i}"))
                            .class("ext-gear")
                            .on_click(cx.listener({
                                let id = ext.id.clone();
                                move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if this.ext_menu.as_deref() == Some(id.as_str()) {
                                        this.ext_menu = None;
                                    } else {
                                        this.ext_menu = Some(id.clone());
                                    }
                                    cx.notify();
                                }
                            }))
                            .child("⚙"),
                    );
                item = item.child(row);
                if menu_open {
                    let global_label = if globally_disabled { "Enable" } else { "Disable" };
                    let workspace_label = if enabled {
                        "Disable (Workspace)"
                    } else {
                        "Enable (Workspace)"
                    };
                    let mut menu = div()
                        .class("ext-menu")
                        .child(
                            div()
                                .id(format!("ext-menu-global-{i}"))
                                .class("ext-menu-item")
                                .on_click(cx.listener({
                                    let id = ext.id.clone();
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_extension_global(&id, cx);
                                    }
                                }))
                                .child(global_label),
                        )
                        .child(
                            div()
                                .id(format!("ext-menu-workspace-{i}"))
                                .class("ext-menu-item")
                                .on_click(cx.listener({
                                    let id = ext.id.clone();
                                    move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_extension_workspace(&id, cx);
                                    }
                                }))
                                .child(workspace_label),
                        );
                    let removable = vsix::is_removable_extension_dir(&ext.path, &config_root)
                        || ws_root.as_ref().is_some_and(|root| {
                            vsix::is_removable_extension_dir(&ext.path, root)
                        });
                    if removable {
                        let id = ext.id.clone();
                        let dir = ext.path.clone();
                        menu = menu.child(
                            div()
                                .id(format!("ext-menu-uninstall-{i}"))
                                .class("ext-menu-item danger")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.uninstall_extension(&id, &dir, cx);
                                }))
                                .child("Uninstall"),
                        );
                    }
                    item = item.child(menu);
                }
                body = body.child(item);
            }
        }

        if !query_lower.is_empty() {
            let results = self.ext_marketplace_results.clone();
            let loading = self.ext_marketplace_loading;
            body = body.child(
                div()
                    .id("ext-marketplace-header")
                    .class("section-header")
                    .child(if loading {
                        "MARKETPLACE · searching…".to_string()
                    } else {
                        format!("MARKETPLACE ({})", results.len())
                    }),
            );
            if loading {
                body = body.child(
                    div()
                        .id("ext-market-loading")
                        .class("ext-market-state")
                        .child("Searching Open VSX…"),
                );
            }
            if let Some(err) = self.ext_marketplace_error.clone() {
                body = body.child(
                    div()
                        .id("ext-market-error")
                        .class("ext-market-state error")
                        .child(format!("Marketplace search failed: {err}")),
                );
            }
            if !loading && self.ext_marketplace_error.is_none() && results.is_empty() {
                body = body.child(
                    div()
                        .id("ext-market-empty")
                        .class("ext-market-state")
                        .child("No marketplace extensions found."),
                );
            }
            for (mi, res) in results.iter().enumerate() {
                let installed_version = self
                    .extensions
                    .iter()
                    .find(|e| e.id.eq_ignore_ascii_case(&res.id()))
                    .map(|e| e.version.as_str());
                let installed = installed_version.is_some();
                let pending = self
                    .ext_pending_installs
                    .contains(&res.id().to_ascii_lowercase());
                let same_version = installed_version == Some(res.version.as_str());
                let label = if pending {
                    "Installing…"
                } else if same_version {
                    "Installed"
                } else if installed {
                    "Update"
                } else {
                    "Install"
                };
                let action_class = if pending {
                    "ext-install-btn pending"
                } else if same_version {
                    "ext-install-btn installed"
                } else if installed {
                    "ext-install-btn update"
                } else {
                    "ext-install-btn"
                };
                let icon_el = extension_letter_icon(&res.display_name, &res.id());
                let description = if res.description.is_empty() {
                    res.id()
                } else {
                    res.description.clone()
                };
                let publisher = if res.publisher().is_empty() {
                    "Open VSX".to_string()
                } else {
                    res.publisher().to_string()
                };
                let meta = if res.download_count > 0 {
                    format!(
                        "{} · v{} · {} downloads",
                        publisher, res.version, res.download_count
                    )
                } else {
                    format!("{} · v{}", publisher, res.version)
                };
                let action = div()
                    .id(format!("ext-market-install-{mi}"))
                    .class(action_class)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.install_marketplace_result(mi, cx);
                    }))
                    .child(label);
                body = body.child(
                    div()
                        .id(format!("ext-market-row-{mi}"))
                        .class("ext-market-row")
                        .child(icon_el)
                        .child(
                            div()
                                .class("ext-info")
                                .child(div().class("ext-name").child(res.display_name.clone()))
                                .child(div().class("ext-desc").child(description))
                                .child(div().class("ext-meta").child(meta)),
                        )
                        .child(action),
                );
            }
        }
        body
    }
}


fn serialize_path_uri(path: &Path) -> Value {
    serde_json::json!({
        "$bucodeUri": true,
        "scheme": "file",
        "authority": "",
        "path": path.to_string_lossy(),
        "query": "",
        "fragment": "",
    })
}

fn context_group_parts(group: &str) -> (&str, i64) {
    match group.split_once('@') {
        Some((base, order)) => (base, order.trim().parse::<i64>().unwrap_or(0)),
        None => (group, 0),
    }
}

struct ContextMenuEntry {
    command: String,
    label: String,
    key: String,
    group: String,
    order: usize,
    is_extension: bool,
}

impl Workbench {
    /// Whether `command` should be listed in the command palette after
    /// applying `contributes.menus.commandPalette` entries.
    pub(super) fn command_palette_visible(&self, command: &str) -> bool {
        let ctx = self.key_context();
        let mut has_entries = false;
        for ext in self.extensions.iter().filter(|ext| ext.enabled) {
            for menu in &ext.menus {
                if menu.location != "commandPalette" || menu.command != command {
                    continue;
                }
                has_entries = true;
                let when = menu.when.as_deref().map(str::trim).unwrap_or("");
                if when.is_empty() || ctx.eval(when) {
                    return true;
                }
            }
        }
        !has_entries
    }

    pub(crate) fn render_context_menu_layer(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let state = self.context_menu.clone()?;
        let ctx = match &state.target {
            ContextMenuTarget::Editor => {
                let mut ctx = self.key_context();
                ctx.editor_text_focus = true;
                ctx.editor_focus = true;
                ctx
            }
            ContextMenuTarget::Explorer { path, is_dir } => {
                self.key_context_for_path(path, *is_dir)
            }
        };
        let (location, builtin_defs): (&str, &[(&str, &str)]) = match &state.target {
            ContextMenuTarget::Editor => (
                "editor/context",
                &[
                    ("go.definition", "navigation@10"),
                    ("editor.references", "navigation@20"),
                    ("editor.rename", "1_modification@10"),
                    ("editor.format", "1_modification@20"),
                    ("editor.code_action", "1_modification@30"),
                    ("edit.cut", "9_cutcopypaste@10"),
                    ("edit.copy", "9_cutcopypaste@20"),
                    ("edit.paste", "9_cutcopypaste@30"),
                    ("selection.select_all", "9_cutcopypaste@40"),
                ],
            ),
            ContextMenuTarget::Explorer { .. } => (
                "explorer/context",
                &[
                    ("file.new", "1_modification@10"),
                    ("file.open_folder", "9_cutcopypaste@10"),
                ],
            ),
        };

        let mut entries: Vec<ContextMenuEntry> = Vec::new();
        for (order, (command, group)) in builtin_defs.iter().enumerate() {
            if let Some(cmd) = crate::model::commands::find(command) {
                entries.push(ContextMenuEntry {
                    command: cmd.id.to_string(),
                    label: cmd.title.to_string(),
                    key: cmd.keybinding.unwrap_or("").to_string(),
                    group: (*group).to_string(),
                    order,
                    is_extension: false,
                });
            }
        }

        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut extension_order = 1000usize;
        for ext in self.extensions.iter().filter(|ext| ext.enabled) {
            for menu in &ext.menus {
                if menu.location != location || menu.command.is_empty() {
                    continue;
                }
                let when = menu.when.as_deref().map(str::trim).unwrap_or("");
                if !when.is_empty() && !ctx.eval(when) {
                    continue;
                }
                if !seen.insert(menu.command.clone()) {
                    continue;
                }
                let label = self
                    .ext_commands
                    .iter()
                    .find(|cmd| cmd.command == menu.command)
                    .map(|cmd| cmd.title.clone())
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| menu.command.clone());
                let key = self
                    .keymap
                    .display_for(&menu.command)
                    .unwrap_or("")
                    .to_string();
                entries.push(ContextMenuEntry {
                    command: menu.command.clone(),
                    label,
                    key,
                    group: menu.group.clone().unwrap_or_default(),
                    order: extension_order,
                    is_extension: true,
                });
                extension_order += 1;
            }
        }

        entries.sort_by(|a, b| {
            let (ga, oa) = context_group_parts(&a.group);
            let (gb, ob) = context_group_parts(&b.group);
            ga.cmp(gb)
                .then(oa.cmp(&ob))
                .then(a.order.cmp(&b.order))
        });

        let entry_count = entries.len();
        let menu_w = 250.0;
        let max_x = (self.geom.win_w - menu_w - 8.0).max(8.0);
        let max_y = (self.geom.win_h - (entry_count as f32 * 24.0 + 24.0)).max(8.0);
        let x = state.x.clamp(8.0, max_x);
        let y = state.y.clamp(8.0, max_y);

        let scrim = div().class("menu-scrim").on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.context_menu = None;
                cx.notify();
            }),
        );
        let mut dropdown = div()
            .id("context-menu")
            .class("menu-dropdown context-menu")
            .left(px(x))
            .top(px(y));
        let mut last_group: Option<String> = None;
        for entry in entries {
            let ContextMenuEntry {
                command,
                label,
                key,
                group,
                order: _,
                is_extension,
            } = entry;
            let base_group = context_group_parts(&group).0.to_string();
            if last_group
                .as_deref()
                .is_some_and(|prev| prev != base_group.as_str())
            {
                dropdown = dropdown.child(div().class("menu-sep"));
            }
            last_group = Some(base_group);
            let row_id = if is_extension {
                format!("context-menu-ext-{command}")
            } else {
                format!("context-menu-{command}")
            };
            let click_command = command.clone();
            let click_target = state.target.clone();
            let mut row = div()
                .id(row_id)
                .class("menu-row")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.context_menu = None;
                    if is_extension {
                        let args = match &click_target {
                            ContextMenuTarget::Editor => this
                                .active_doc()
                                .and_then(|open| open.doc.path.clone())
                                .map(|path| vec![serialize_path_uri(&path)])
                                .unwrap_or_default(),
                            ContextMenuTarget::Explorer { path, .. } => {
                                vec![serialize_path_uri(path)]
                            }
                        };
                        this.run_extension_command_with_args(&click_command, args, cx);
                    } else {
                        this.execute_command(&click_command, window, cx);
                    }
                }))
                .child(span().child(label));
            if !key.is_empty() {
                row = row.child(span().class("mkey").child(key));
            }
            dropdown = dropdown.child(row);
        }
        Some(div().child(scrim).child(dropdown))
    }
}
