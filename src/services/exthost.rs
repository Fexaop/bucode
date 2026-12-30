// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) bucode contributors
//
//! Minimal VS Code-compatible extension host backed by a Bun subprocess.
//!
//! `ExtensionHost::start` extracts the embedded host (`host.js`) and
//! `vscode` shim (`vscode-shim.js`, its lazily loaded feature modules, plus a
//! tiny `node_modules/vscode` package)
//! into a content-addressed cache directory, spawns `bun --no-install <host.js>` and speaks
//! newline-delimited JSON over its stdin/stdout:
//!
//! * parent -> host: [`ExtHostMessage`] (init handshake, command execution,
//!   document lifecycle, active editor snapshot, settings snapshot, edit acks,
//!   shutdown).
//! * host -> parent: [`ExtHostEvent`] values delivered to the callback from
//!   reader/stderr threads.
//!
//! Extensions are plain folders under an extensions directory, each with a
//! `package.json` (`name`, `version`, `main`, `activationEvents`,
//! `contributes.commands`) and JS entry point. They `require('vscode')`; the
//! shim is resolved through `NODE_PATH` set on the child process, so no npm
//! install or network access is needed. The supported `vscode` API subset is
//! implemented in `exthost/vscode-shim.js`.
//!
//! Activation is lazy: extensions with `activationEvents` containing `*` or
//! `onStartupFinished` activate right after the `ready` event; others activate
//! when a contributed command (or an `onCommand:<id>` activation event) is
//! executed by the parent, and activation failures are reported as
//! [`ExtHostEvent::Log`] without taking the host down.
//!
//! Edits requested through `window.activeTextEditor.edit(...)` are emitted as
//! [`ExtHostEvent::ApplyEdits`] with 0-based line/character positions. The
//! extension-side promise resolves to `true` when the parent calls
//! [`ExtensionHost::ack_edit`] with `ok = true` (or after a short fallback
//! timeout if the parent never acknowledges), and to `false` when acknowledged
//! with `ok = false`.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const HOST_JS: &str = include_str!("exthost/host.js");
const SHIM_JS: &str = include_str!("exthost/vscode-shim.js");
const SHIM_DEBUG_JS: &str = include_str!("exthost/vscode-shim-debug.js");
const SHIM_LM_JS: &str = include_str!("exthost/vscode-shim-lm.js");
const SHIM_PACKAGE_JSON: &str =
    "{\n  \"name\": \"vscode\",\n  \"version\": \"0.0.0\",\n  \"main\": \"index.js\"\n}\n";
const SHIM_INDEX_JS: &str = "module.exports = require('../../vscode-shim.js');\n";
/// CommonJS entrypoint spawned instead of `host.js` directly. This mirrors
/// VS Code's extension-host main module layout (`app/out/bootstrap-fork.js`)
/// so extensions reading `require.main.filename` resolve the staged app's
/// `out/` directory, and sets `_VSCODE_FILE_ROOT` for extensions that fall
/// back to it.
const APP_BOOTSTRAP_JS: &str = r#"'use strict';
const appOut = __dirname;
globalThis._VSCODE_FILE_ROOT = appOut;
import('../../host.js').catch((err) => {
  console.error('[bucode exthost] failed to start host:', err);
  process.exit(1);
});
"#;
const APP_OUT_PACKAGE_JSON: &str = "{\n  \"type\": \"commonjs\"\n}\n";
const APP_MAIN_JS: &str = "// bucode extension host compatibility placeholder\n";
const APP_WORKBENCH_DESKTOP_JS: &str =
    "// bucode extension host compatibility placeholder\n";
const APP_WORKBENCH_DESKTOP_CSS: &str =
    "/* bucode extension host compatibility placeholder */\n";
const APP_WORKBENCH_HTML: &str = r#"<!DOCTYPE html>
<html>
  <head>
    <meta charset="utf-8" />
    <title>bucode</title>
  </head>
  <body>
    <!-- bucode extension host compatibility placeholder -->
  </body>
</html>
"#;
/// Minimal VS Code-compatible `product.json` staged at the root of the
/// private virtual app installation. Extensions resolve `vscode.env.appRoot`
/// to that directory and read product metadata (commit/quality/version/server
/// fields) at activation.
const PRODUCT_JSON: &str = r#"{
  "nameShort": "bucode",
  "nameLong": "bucode",
  "applicationName": "bucode",
  "dataFolderName": ".bucode",
  "serverDataFolderName": ".bucode-server",
  "serverApplicationName": "bucode-server",
  "version": "1.151.0",
  "quality": "stable",
  "commit": "0000000000000000000000000000000000000000",
  "date": "2026-01-01T00:00:00.000Z",
  "extensionsGallery": {
    "serviceUrl": "https://marketplace.visualstudio.com/_apis/public/gallery",
    "itemUrl": "https://marketplace.visualstudio.com/items"
  }
}
"#;
/// Default localization configuration exposed to extensions through
/// `VSCODE_NLS_CONFIG` when the parent environment does not set one.
const DEFAULT_NLS_CONFIG: &str = "{\"locale\":\"en\",\"userLocale\":\"en\",\"osLocale\":\"en\",\"resolvedLanguage\":\"en\",\"defaultLanguage\":\"en\",\"availableLanguages\":{}}";

/// Maximum number of newline-delimited messages queued for the writer thread.
/// Sends never block the UI thread: when the queue is full the message is
/// dropped and `send` returns `false`.
const OUTBOUND_QUEUE_CAPACITY: usize = 1024;
/// Maximum bytes buffered from one extension-host stdout line. A buggy or
/// hostile host cannot make the parent allocate an unbounded line; oversized
/// lines are drained through the next newline and reported as a protocol error.
const MAX_HOST_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum bytes kept from one extension-host stderr log line.
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
/// Maximum bytes of an invalid host event echoed into a log message.
const MAX_INVALID_EVENT_PREVIEW_BYTES: usize = 512;
/// Maximum text edits carried by one chat response edit part.
pub const MAX_CHAT_PART_EDITS: usize = 64;
/// Maximum file operations carried by one chat response edit part.
pub const MAX_CHAT_PART_FILE_OPS: usize = 16;
/// Maximum total replacement text bytes across a chat response edit part.
pub const MAX_CHAT_PART_EDIT_TEXT_BYTES: usize = 64 * 1024;
/// Maximum bytes of a single file path in a chat response edit part.
pub const MAX_CHAT_PART_PATH_BYTES: usize = 4 * 1024;
/// Maximum bytes of the display URI in a chat response edit part.
pub const MAX_CHAT_PART_EDIT_URI_BYTES: usize = 4 * 1024;

/// Callback receiving events from the extension host.
pub type ExtHostEventCallback = Arc<dyn Fn(ExtHostEvent) + Send + Sync>;

/// Options for spawning an extension host.
#[derive(Clone, Debug)]
pub struct ExtensionHostOptions {
    /// Explicit extensions directory. When `None`, the host scans
    /// [`ExtensionHost::default_extensions_dirs`] for the workspace root.
    pub extensions_dir: Option<PathBuf>,
    /// Additional extension directories to scan in order (after
    /// `extensions_dir`, or together with the defaults when it is `None`).
    /// Used to pick up VS Code-compatible extension folders directly.
    pub extensions_dirs: Vec<PathBuf>,
    /// Workspace root exposed to extensions (`workspace.rootPath`,
    /// `workspace.workspaceFolders`) and used as the host's working directory.
    pub workspace_root: Option<PathBuf>,
    /// Initial settings snapshot served by `workspace.getConfiguration`.
    pub settings: Value,
    /// Extension ids disabled globally or for this workspace. Disabled
    /// extensions are still listed, but commands/themes are not loaded and
    /// they are never activated.
    pub disabled_extensions: Vec<String>,
    /// Persistent extension storage root (the user-data directory, e.g.
    /// `<config>/User`). The host stores `globalState`, `workspaceState` and
    /// `secrets` beneath `globalStorage/` and `workspaceStorage/`. When
    /// `None`, storage is ephemeral per host process.
    pub storage_dir: Option<PathBuf>,
    /// Bun executable (default `bun`). Missing executables fail `start` with a
    /// clear error instead of panicking.
    pub bun: Option<String>,
    /// Override the directory where the embedded scripts are extracted.
    pub cache_dir: Option<PathBuf>,
    /// Initial color theme kind (`dark`, `light`, `high-contrast`) exposed to
    /// `vscode.window.activeColorTheme`.
    pub theme_kind: Option<String>,
    /// Whether the host is driven by the integrated workbench (as opposed to
    /// standalone/raw protocol tests). Enables bridge-based task execution.
    pub workbench: bool,
    /// Extra environment variables applied to the Bun host process.
    pub env: Vec<(String, String)>,
}

impl Default for ExtensionHostOptions {
    fn default() -> Self {
        Self {
            extensions_dir: None,
            extensions_dirs: Vec::new(),
            workspace_root: None,
            settings: Value::Object(serde_json::Map::new()),
            disabled_extensions: Vec::new(),
            storage_dir: None,
            bun: None,
            cache_dir: None,
            theme_kind: None,
            workbench: false,
            env: Vec::new(),
        }
    }
}

impl ExtensionHostOptions {
    pub fn with_extensions_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.extensions_dir = Some(dir.into());
        self
    }

    pub fn with_extensions_dirs(mut self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        self.extensions_dirs = dirs.into_iter().collect();
        self
    }

    pub fn with_workspace_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.workspace_root = Some(root.into());
        self
    }

    pub fn with_settings(mut self, settings: Value) -> Self {
        self.settings = settings;
        self
    }

    pub fn with_disabled_extensions(mut self, ids: impl IntoIterator<Item = String>) -> Self {
        self.disabled_extensions = ids.into_iter().collect();
        self
    }

    pub fn with_storage_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.storage_dir = Some(dir.into());
        self
    }

    pub fn with_theme_kind(mut self, kind: impl Into<String>) -> Self {
        self.theme_kind = Some(kind.into());
        self
    }

    pub fn with_workbench(mut self, workbench: bool) -> Self {
        self.workbench = workbench;
        self
    }

    pub fn with_bun(mut self, bun: impl Into<String>) -> Self {
        self.bun = Some(bun.into());
        self
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }
}

/// One discovered extension manifest.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionInfo {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub publisher: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub icon: Option<PathBuf>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub path: PathBuf,
    #[serde(default)]
    pub main: String,
    /// `contributes.themes` entries (resolved to absolute file paths).
    #[serde(default)]
    pub themes: Vec<ThemeContribution>,
    /// `contributes.iconThemes` entries (resolved to absolute file paths).
    #[serde(default)]
    pub icon_themes: Vec<IconThemeContribution>,
    /// `contributes.viewsContainers.activitybar` entries.
    #[serde(default)]
    pub view_containers: Vec<ViewContainerContribution>,
    /// `contributes.views` entries (tree/webview views in any container).
    #[serde(default)]
    pub views: Vec<ViewContribution>,
    /// `contributes.icons` entries (custom icon fonts).
    #[serde(default)]
    pub icons: Vec<IconContribution>,
    /// `contributes.keybindings` entries.
    #[serde(default)]
    pub keybindings: Vec<KeybindingContribution>,
    /// Flattened `contributes.menus` entries (one per location/item).
    #[serde(default)]
    pub menus: Vec<MenuContribution>,
    /// `contributes.languages` entries.
    #[serde(default)]
    pub languages: Vec<LanguageContribution>,
    /// `contributes.grammars` entries (resolved to absolute paths).
    #[serde(default)]
    pub grammars: Vec<GrammarContribution>,
    /// `contributes.chatParticipants` entries.
    #[serde(default)]
    pub chat_participants: Vec<ChatParticipantContribution>,
    /// `contributes.viewsWelcome` entries.
    #[serde(default)]
    pub view_welcomes: Vec<ViewWelcomeContribution>,
    /// `contributes.customEditors` entries.
    #[serde(default)]
    pub custom_editors: Vec<CustomEditorContribution>,
    /// `contributes.submenus` entries.
    #[serde(default)]
    pub submenus: Vec<SubmenuContribution>,
    /// Whether the extension is enabled (false when disabled globally or in
    /// this workspace). Disabled extensions are listed but never activated.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Whether activation failed. Failed extensions stay listed so their
    /// failure reason can be shown, but their commands and menus are not
    /// advertised or executed.
    #[serde(default)]
    pub failed: bool,
    /// Human-readable activation failure reason when `failed` is true.
    #[serde(default)]
    pub failed_reason: Option<String>,
}

fn default_enabled() -> bool {
    true
}

/// One color theme declared in an extension's `contributes.themes`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeContribution {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub path: PathBuf,
    #[serde(default)]
    pub extension: Option<String>,
    /// VS Code `uiTheme` hint (`vs-dark`, `vs`, `vs-light`, `hc-black`).
    #[serde(default)]
    pub ui_theme: Option<String>,
}

/// One icon theme declared in an extension's `contributes.iconThemes`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IconThemeContribution {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub path: PathBuf,
    #[serde(default)]
    pub extension: Option<String>,
}

/// One glyph definition from `contributes.icons.<id>`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IconDefinition {
    #[serde(default)]
    pub font_path: PathBuf,
    #[serde(default)]
    pub font_character: String,
}

/// One custom icon font glyph declared in `contributes.icons`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IconContribution {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "default")]
    pub default_definition: Option<IconDefinition>,
    #[serde(default)]
    pub light: Option<IconDefinition>,
    #[serde(default)]
    pub dark: Option<IconDefinition>,
    #[serde(default)]
    pub extension: Option<String>,
}

/// One activity-bar view container declared in
/// `contributes.viewsContainers.activitybar`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewContainerContribution {
    #[serde(default)]
    pub id: String,
    #[serde(default = "default_view_container_location")]
    pub location: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub icon: Option<PathBuf>,
    /// Named icon (`$(codicon-or-custom-id)` or `codicon-*`) when the manifest
    /// did not reference an image file.
    #[serde(default)]
    pub icon_name: Option<String>,
    #[serde(default)]
    pub when: Option<String>,
    #[serde(default)]
    pub extension: Option<String>,
}

fn default_view_container_location() -> String {
    "activitybar".into()
}

/// One welcome view declared in an extension's `contributes.viewsWelcome`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewWelcomeContribution {
    #[serde(default)]
    pub view: String,
    #[serde(default)]
    pub contents: String,
    #[serde(default)]
    pub when: Option<String>,
    #[serde(default)]
    pub extension: Option<String>,
}

/// One submenu declared in an extension's `contributes.submenus`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmenuContribution {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub extension: Option<String>,
}

/// One selector declared in a custom editor's `selector` / `selectors`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomEditorSelector {
    #[serde(default)]
    pub filename_pattern: Option<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default)]
    pub scheme: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
}

/// One custom editor declared in an extension's `contributes.customEditors`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomEditorContribution {
    #[serde(default)]
    pub view_type: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default, alias = "selector")]
    pub selectors: Vec<CustomEditorSelector>,
    #[serde(default)]
    pub priority: Option<String>,
    #[serde(default)]
    pub extension: Option<String>,
}

/// `remoteName` accepts either one remote authority or a list of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ViewRemoteName {
    One(String),
    Many(Vec<String>),
}

/// One contributed view (`contributes.views.<container>`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewContribution {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub container: String,
    /// View kind (`tree` or `webview`). `type` is the manifest key.
    #[serde(rename = "type", default = "default_view_kind")]
    pub kind: String,
    #[serde(default)]
    pub icon: Option<PathBuf>,
    /// Named icon (`$(codicon-or-custom-id)` or `codicon-*`) when the manifest
    /// did not reference an image file.
    #[serde(default)]
    pub icon_name: Option<String>,
    #[serde(default)]
    pub when: Option<String>,
    /// Initial visibility (`visible`, `hidden`, or `collapsed`).
    #[serde(default)]
    pub visibility: Option<String>,
    /// Title used when the view is moved out of its original container.
    #[serde(default)]
    pub contextual_title: Option<String>,
    /// Initial flex size respected only for views in their own container.
    #[serde(default)]
    pub initial_size: Option<f64>,
    /// Ordering group used by containers with a view order delegate.
    #[serde(default)]
    pub group: Option<String>,
    /// Remote authorities the view belongs to.
    #[serde(default)]
    pub remote_name: Option<ViewRemoteName>,
    /// Proposed-API accessibility help markdown.
    #[serde(default)]
    pub accessibility_help_content: Option<String>,
    #[serde(default)]
    pub extension: Option<String>,
}

fn default_view_kind() -> String {
    "tree".to_string()
}

/// One command declared in an extension's `contributes.commands`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandContribution {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub extension: Option<String>,
    #[serde(default)]
    pub enablement: Option<String>,
    #[serde(default)]
    pub short_title: Option<String>,
    #[serde(default)]
    pub when: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub callback_name: Option<String>,
}

/// One keybinding declared in an extension's `contributes.keybindings`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeybindingContribution {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub when: Option<String>,
    #[serde(default)]
    pub mac: Option<String>,
    #[serde(default)]
    pub linux: Option<String>,
    #[serde(default)]
    pub win: Option<String>,
    #[serde(default)]
    pub extension: Option<String>,
}

/// One entry from `contributes.menus.<location>`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MenuContribution {
    /// Menu location, e.g. `commandPalette`, `editor/context`, `explorer/context`.
    #[serde(default)]
    pub location: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub when: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
    #[serde(default)]
    pub alt: Option<String>,
    #[serde(default)]
    pub submenu: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub extension: Option<String>,
}

/// One entry from `contributes.languages`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanguageContribution {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub filenames: Vec<String>,
    #[serde(default)]
    pub filename_patterns: Vec<String>,
    /// Resolved `configuration` JSON(C) path (language configuration).
    #[serde(default)]
    pub configuration: Option<PathBuf>,
    #[serde(default)]
    pub extension: Option<String>,
}

/// One entry from `contributes.grammars`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrammarContribution {
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub scope_name: String,
    #[serde(default)]
    pub path: PathBuf,
    #[serde(default)]
    pub extension: Option<String>,
}

/// One command declared by a contributed chat participant.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatParticipantCommand {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// One chat participant declared in an extension's
/// `contributes.chatParticipants`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatParticipantContribution {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub full_name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub is_sticky: bool,
    #[serde(default)]
    pub is_default: bool,
    /// Participant locations (`panel`, `editor`, `terminal`, `notebook`).
    #[serde(default)]
    pub locations: Vec<String>,
    /// Default chat modes (`ask`, `edit`, `agent`) supported by the participant.
    #[serde(default)]
    pub modes: Vec<String>,
    #[serde(default)]
    pub commands: Vec<ChatParticipantCommand>,
    #[serde(default)]
    pub extension: Option<String>,
}

/// Snapshot of the active editor sent to the extension host. `text` is the
/// full document text; positions are 0-based line/character.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveEditorSnapshot {
    pub path: PathBuf,
    #[serde(default = "plaintext")]
    pub language_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default = "initial_version")]
    pub version: i64,
    /// Current selection anchor (orientation start) and active cursor. Positions
    /// use 0-based line and UTF-16 character units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<ExtSelection>,
}

/// Editor context attached to an in-editor chat request. `text` is the full
/// document text; `version` matches the editor's document version; ranges use
/// 0-based lines and UTF-16 character units.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtChatEditorContext {
    pub path: PathBuf,
    #[serde(default = "plaintext")]
    pub language_id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default = "initial_version")]
    pub version: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<ExtSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole_range: Option<ExtRange>,
}

fn plaintext() -> String {
    "plaintext".to_string()
}

fn initial_version() -> i64 {
    1
}

impl ActiveEditorSnapshot {
    pub fn new(
        path: impl Into<PathBuf>,
        language_id: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            language_id: language_id.into(),
            text: text.into(),
            version: 1,
            selection: None,
        }
    }

    pub fn with_version(mut self, version: i64) -> Self {
        self.version = version;
        self
    }

    pub fn with_selection(mut self, selection: ExtSelection) -> Self {
        self.selection = Some(selection);
        self
    }
}

/// A selection in a document (VS Code's `anchor` to `active` direction).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtSelection {
    #[serde(default)]
    pub anchor: ExtPosition,
    #[serde(default)]
    pub active: ExtPosition,
}

impl ExtSelection {
    pub fn new(anchor: ExtPosition, active: ExtPosition) -> Self {
        Self { anchor, active }
    }
}

/// One text edit in a `WorkspaceEdit`, grouped by file path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtWorkspaceTextEdit {
    pub path: PathBuf,
    #[serde(default)]
    pub start: ExtPosition,
    #[serde(default)]
    pub end: ExtPosition,
    #[serde(default)]
    pub text: String,
}

/// File/folder operations in a `WorkspaceEdit` (`createFile`, `deleteFile`,
/// `renameFile`). Applied in order before text edits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ExtFileOperation {
    Create {
        path: PathBuf,
        #[serde(default)]
        overwrite: bool,
        #[serde(default, rename = "ignoreIfExists")]
        ignore_if_exists: bool,
    },
    Delete {
        path: PathBuf,
        #[serde(default)]
        recursive: bool,
        #[serde(default, rename = "ignoreIfNotExists")]
        ignore_if_not_exists: bool,
    },
    Rename {
        #[serde(rename = "oldPath")]
        old_path: PathBuf,
        #[serde(rename = "newPath")]
        new_path: PathBuf,
        #[serde(default)]
        overwrite: bool,
        #[serde(default, rename = "ignoreIfExists")]
        ignore_if_exists: bool,
    },
}

/// One incremental text replacement in the extension host's copy of a
/// document. Positions use LSP's 0-based line and UTF-16 character units.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtTextChange {
    pub start: ExtPosition,
    pub end: ExtPosition,
    pub text: String,
}

/// 0-based line/character position used by [`ExtEdit`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtPosition {
    pub line: u32,
    pub character: u32,
}

impl ExtPosition {
    pub fn new(line: u32, character: u32) -> Self {
        Self { line, character }
    }
}

/// Serialized 0-based line/UTF-16 character range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtRange {
    pub start: ExtPosition,
    pub end: ExtPosition,
}

/// One edit operation produced by `TextEditorEdit` (`insert`, `replace` or
/// `delete`). `insert` is represented as an empty range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtEdit {
    pub start: ExtPosition,
    pub end: ExtPosition,
    pub text: String,
}

/// One diagnostic published by an extension `DiagnosticCollection`
/// (`languages.createDiagnosticCollection`). Severity is the VS Code enum
/// (0 error, 1 warning, 2 information, 3 hint).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtDiagnostic {
    #[serde(default)]
    pub start: ExtPosition,
    #[serde(default)]
    pub end: ExtPosition,
    #[serde(default)]
    pub severity: u8,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
}

/// Screen-reader metadata attached to an extension status bar item
/// (`StatusBarItem.accessibilityInformation`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtAccessibilityInformation {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub role: Option<String>,
}

/// One item shown in an extension UI prompt (`window.showQuickPick` /
/// `window.showInformationMessage` with actions).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtUiItem {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub picked: bool,
    #[serde(default)]
    pub is_close_affordance: bool,
}

/// One serialized node returned by a `TreeDataProvider`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtTreeItem {
    #[serde(default)]
    pub handle: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub tooltip: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    /// 0 = none, 1 = collapsed, 2 = expanded.
    #[serde(default)]
    pub collapsible_state: u8,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub context_value: Option<String>,
    #[serde(default)]
    pub command: Option<ExtTreeCommand>,
    #[serde(default)]
    pub resource_uri: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtTreeCommand {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub arguments: Vec<Value>,
}

/// Snapshot of the active debug session mirrored into `vscode.debug`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtDebugSession {
    pub id: String,
    #[serde(rename = "type")]
    pub debug_type: String,
    pub name: String,
    #[serde(default)]
    pub configuration: Value,
    /// Workspace root path; exposed as the session's `workspaceFolder`.
    #[serde(default)]
    pub workspace_folder: Option<PathBuf>,
}

fn path_is_empty(path: &PathBuf) -> bool {
    path.as_os_str().is_empty()
}

/// One breakpoint mirrored between the core debugger and `vscode.debug`.
/// Source breakpoints use `path`/`line` (zero-based); function breakpoints set
/// `functionName` and leave `path` empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtDebugBreakpoint {
    pub id: String,
    #[serde(default, skip_serializing_if = "path_is_empty")]
    pub path: PathBuf,
    #[serde(default)]
    pub line: usize,
    /// Zero-based column for inline source breakpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function_name: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub condition: Option<String>,
    #[serde(default)]
    pub hit_condition: Option<String>,
    #[serde(default)]
    pub log_message: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Messages sent from Rust to the Bun extension host.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ExtHostMessage {
ExecuteCommand {
        id: i64,
        command: String,
        #[serde(default)]
        args: Vec<Value>,
    },
DidOpen {
        path: PathBuf,
        #[serde(rename = "languageId")]
        language_id: String,
        text: String,
        version: i64,
    },
DidChange {
        path: PathBuf,
        text: String,
        version: i64,
    },
    /// Incremental document change: the host applies the sequential UTF-16
    /// ranges to its existing copy. Avoids serializing a whole large document
    /// over the pipe on every keystroke.
DidChangeIncremental {
        path: PathBuf,
        changes: Vec<ExtTextChange>,
        version: i64,
    },
    #[serde(rename = "didSave")]
    DidSave { path: PathBuf },
    #[serde(rename = "didClose")]
    DidClose { path: PathBuf },
    /// Filesystem change observed by the workbench watcher. The host matches
    /// it against `workspace.createFileSystemWatcher` patterns and fires the
    /// corresponding create/change/delete events.
    #[serde(rename = "fileSystemEvent")]
    FileSystemEvent { kind: String, path: PathBuf },
    #[serde(rename = "setActiveEditor")]
    SetActiveEditor {
        editor: Option<ActiveEditorSnapshot>,
    },
UpdateSettings { settings: Value },
AckEdit { id: i64, ok: bool },
    /// Generic acknowledgement for host -> parent requests (show document,
    /// save, workspace edits, clipboard, terminal/output). `value` carries
    /// read results such as clipboard text.
Ack {
        id: i64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Value>,
    },
AckSettingUpdate {
        id: i64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Active debug session and breakpoint snapshot. The host diffs this
    /// against its local state to fire `vscode.debug` events.
DebugState {
        #[serde(rename = "activeSession")]
        active_session: Option<ExtDebugSession>,
        breakpoints: Vec<ExtDebugBreakpoint>,
    },
    /// Result for a host -> parent debug request (`startDebugging`,
    /// `stopDebugging`, `addBreakpoints`, `removeBreakpoints`). `breakpoints`
    /// carries the authoritative list for breakpoint mutations.
AckDebug {
        id: i64,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        breakpoints: Option<Vec<ExtDebugBreakpoint>>,
    },
GetTreeChildren {
        id: i64,
        #[serde(rename = "viewId")]
        view_id: String,
        #[serde(default)]
        parent: Option<String>,
    },
UiResponse { id: i64, value: Value },
ProgressCancel { id: i64 },
SetThemeKind { kind: String },
SetLogLevel { level: u32 },
WebviewMessage {
        #[serde(rename = "panelId")]
        panel_id: String,
        message: Value,
    },
DisposeWebview {
        #[serde(rename = "panelId")]
        panel_id: String,
    },
    /// Resolve a contributed `type: "webview"` view through its registered
    /// `WebviewViewProvider` (lazily activating `onView:<id>` extensions).
    #[serde(rename = "resolveWebviewView")]
    ResolveWebviewView {
        #[serde(rename = "viewId")]
        view_id: String,
    },
    /// Deliver a message from a sidebar webview view to its extension.
    #[serde(rename = "webviewViewMessage")]
    WebviewViewMessage {
        #[serde(rename = "viewId")]
        view_id: String,
        message: Value,
    },
    /// Deliver a system-wide URI to registered `window.registerUriHandler`
    /// handlers (lazily activating `onUri` extensions).
    #[serde(rename = "handleUri")]
    HandleUri { uri: String },
    /// Restore a serialized webview panel through a registered
    /// `window.registerWebviewPanelSerializer` provider (lazily activating
    /// `onWebviewPanel:<viewType>` extensions).
    #[serde(rename = "restoreWebviewPanel")]
    RestoreWebviewPanel {
        #[serde(rename = "panelId")]
        panel_id: String,
        #[serde(rename = "viewType")]
        view_type: String,
        title: String,
        state: Value,
    },
    /// Launch a contributed terminal profile through its registered
    /// `window.registerTerminalProfileProvider` provider (lazily activating
    /// `onTerminalProfile:<id>` extensions).
    #[serde(rename = "launchTerminalProfile")]
    LaunchTerminalProfile { id: String },
    /// Open a custom editor through its registered
    /// `window.registerCustomEditorProvider` provider (lazily activating
    /// `onCustomEditor:<viewType>` extensions).
    #[serde(rename = "openCustomEditor")]
    OpenCustomEditor {
        #[serde(rename = "panelId")]
        panel_id: String,
        #[serde(rename = "viewType")]
        view_type: String,
        path: PathBuf,
        title: String,
    },
    /// The workbench opened an extension pseudoterminal terminal; call its
    /// `Pseudoterminal.open(dimensions)` and start forwarding pty events.
    #[serde(rename = "terminalPtyOpen")]
    TerminalPtyOpen { id: i64, rows: u16, cols: u16 },
    /// User input (or generated VT reply) for an extension pseudoterminal.
    #[serde(rename = "terminalPtyInput")]
    TerminalPtyInput { id: i64, data: String },
    /// Panel dimensions changed for an extension pseudoterminal.
    #[serde(rename = "terminalPtyResize")]
    TerminalPtyResize { id: i64, rows: u16, cols: u16 },
    /// The workbench closed/was asked to close an extension pseudoterminal.
    #[serde(rename = "terminalPtyClose")]
    TerminalPtyClose { id: i64 },
    /// Ask extension language providers (`vscode.languages.register*Provider`)
    /// to answer a request for an open document. `kind` selects the provider
    /// family (completion, hover, definition, documentSymbol, formatting,
    /// rangeFormatting, codeAction, references, rename).
LanguageRequest {
        id: i64,
        kind: String,
        path: PathBuf,
        #[serde(rename = "languageId")]
        language_id: String,
        line: u32,
        character: u32,
        #[serde(
            default,
            rename = "endLine",
            skip_serializing_if = "Option::is_none"
        )]
        end_line: Option<u32>,
        #[serde(
            default,
            rename = "endCharacter",
            skip_serializing_if = "Option::is_none"
        )]
        end_character: Option<u32>,
        #[serde(
            default,
            rename = "triggerKind",
            skip_serializing_if = "Option::is_none"
        )]
        trigger_kind: Option<u32>,
        #[serde(
            default,
            rename = "triggerCharacter",
            skip_serializing_if = "Option::is_none"
        )]
        trigger_character: Option<String>,
        #[serde(
            default,
            rename = "newName",
            skip_serializing_if = "Option::is_none"
        )]
        new_name: Option<String>,
        #[serde(default)]
        context: Value,
    },
    /// Invoke a chat participant registered through
    /// `vscode.chat.createChatParticipant`.
    #[serde(rename = "chatRequest")]
    ChatRequest {
        id: i64,
        participant: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        prompt: String,
        /// VS Code ChatLocation: 1 = Panel, 4 = Editor.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<u8>,
        #[serde(
            default,
            rename = "editorContext",
            skip_serializing_if = "Option::is_none"
        )]
        editor_context: Option<ExtChatEditorContext>,
    },
    /// Cancel an in-flight chat request.
    #[serde(rename = "chatCancel")]
    ChatCancel { id: i64 },
    /// Seed a participant's conversation history with complete prior turns
    /// (`workbench.action.chat.open` `previousRequests`).
    #[serde(rename = "chatSeedHistory")]
    ChatSeedHistory {
        participant: String,
        requests: Vec<ExtChatPreviousRequest>,
    },
AckTask {
        id: i64,
        ok: bool,
        #[serde(default)]
        error: Option<String>,
    },
TaskEnded {
        #[serde(rename = "executionId")]
        execution_id: String,
        #[serde(rename = "exitCode", default)]
        exit_code: Option<i32>,
    },
TaskInput {
        #[serde(rename = "executionId")]
        execution_id: String,
        data: String,
    },
    /// Ask the extension host to fetch its task providers and execute the
    /// named task (used for `preLaunchTask` resolution).
ExecuteTaskByName {
        id: i64,
        name: String,
    },
    /// Raw DAP message observed by the workbench, forwarded to registered
    /// `vscode.debug.registerDebugAdapterTrackerFactory` trackers.
DebugTrackerMessage {
        #[serde(rename = "sessionId")]
        session_id: String,
        /// `toAdapter` or `fromAdapter`.
        direction: String,
        message: Value,
    },
    /// Debug adapter process exited; forwarded to tracker `onExit`.
DebugTrackerExit {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(default)]
        code: Option<i32>,
    },
    /// Custom DAP event forwarded to `onDidReceiveDebugSessionCustomEvent`.
DebugCustomEvent {
        #[serde(rename = "sessionId")]
        session_id: String,
        event: String,
        body: Value,
    },
    /// Ask registered debug configuration providers for initial
    /// configurations (used when creating launch.json).
DebugProvideConfigurations {
        id: i64,
        #[serde(default)]
        folder: Option<PathBuf>,
        #[serde(rename = "triggerKind", default)]
        trigger_kind: Option<u8>,
    },
    /// Resolve one launch configuration through extension providers.
    /// `substituted` selects
    /// `resolveDebugConfigurationWithSubstitutedVariables` instead of
    /// `resolveDebugConfiguration`.
DebugResolveConfiguration {
        id: i64,
        configuration: Value,
        #[serde(default)]
        folder: Option<PathBuf>,
        #[serde(default)]
        substituted: bool,
    },
    /// Ask registered debug adapter descriptor factories for an executable
    /// descriptor for a session. `executable` is the fallback adapter command
    /// derived from launch config/settings when available.
DebugAdapterDescriptor {
        id: i64,
        session: ExtDebugSession,
        #[serde(default)]
        executable: Option<Value>,
    },
Shutdown,
}

/// One serialized extension task execution request (`vscode.tasks.executeTask`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtTaskExecution {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub source: String,
    /// `shell` or `process`.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub command_line: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub process: Option<String>,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub shell_path: Option<String>,
    #[serde(default)]
    pub shell_args: Vec<String>,
    #[serde(default)]
    pub is_background: bool,
    #[serde(default)]
    pub problem_matchers: Vec<String>,
    #[serde(default)]
    pub problem_matcher_defs: Vec<crate::model::task::ProblemMatcherDef>,
}

/// One lightweight QuickPick row sent from the extension host.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtQuickPickItem {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub kind: i64,
    #[serde(default)]
    pub picked: bool,
}

/// One streaming response part pushed by a chat participant.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtChatPart {
    /// `markdown`, `progress`, `anchor`, `reference`, `button`, `filetree`,
    /// `textEdit`, or `workspaceEdit`.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub uri: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<Value>,
    /// Marks a `textEdit` part whose edits are already finished; an `isDone`
    /// marker without edits must not become an empty edit card.
    #[serde(default)]
    pub is_done: bool,
    /// Text edits for `textEdit` / `workspaceEdit` parts, in the same shape as
    /// [`ExtWorkspaceTextEdit`].
    #[serde(default)]
    pub edits: Vec<ExtWorkspaceTextEdit>,
    /// File operations for `workspaceEdit` parts, in the same shape as
    /// [`ExtFileOperation`].
    #[serde(default, rename = "fileOperations")]
    pub file_operations: Vec<ExtFileOperation>,
}

/// A followup suggestion returned by a chat participant.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtChatFollowup {
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub participant: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
}

/// One historical request/response pair injected through
/// `workbench.action.chat.open`'s `previousRequests`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtChatPreviousRequest {
    #[serde(default)]
    pub request: String,
    #[serde(default)]
    pub response: String,
}

/// Events emitted by the Bun extension host (plus `Exited`, generated when
/// the subprocess is reaped).
#[derive(Clone, Debug, PartialEq)]
pub enum ExtHostEvent {
    /// Manifest discovery finished. `Ready` is always emitted once, before
    /// eager (`*` / `onStartupFinished`) activation runs.
Ready {
        extensions: Vec<ExtensionInfo>,
        commands: Vec<CommandContribution>,
    },
    /// An extension failed to activate. Commands contributed by this
    /// extension must no longer be advertised or executed.
    ExtensionFailed { id: String, error: String },
    /// Host logs and extension stderr output.
Log { message: String },
    /// `window.showInformationMessage` / warning / error.
Message { level: String, text: String },
    /// Interactive UI request that needs a response via
    /// [`ExtensionHost::send_ui_response`]. `kind` is `quickPick`, `message`,
    /// `inputBox`, `openDialog`, `saveDialog`, or `workspaceFolderPick`.
UiRequest {
        request_id: i64,
        kind: String,
        title: String,
        message: String,
        prompt: String,
        placeholder: String,
        value: String,
        password: bool,
        can_pick_many: bool,
        validation_message: Option<String>,
        level: Option<String>,
        items: Vec<ExtUiItem>,
        options: Value,
    },
    /// A `window.withProgress` task started.
ProgressStart {
        request_id: i64,
        title: String,
        location: String,
        cancellable: bool,
    },
    /// Progress task reported a message and/or percentage.
ProgressUpdate {
        request_id: i64,
        message: String,
        value: Option<f64>,
    },
    /// A `window.withProgress` task finished.
ProgressEnd { request_id: i64 },
    /// Status bar item creation/update (`visible == false` when hidden or
    /// disposed).
StatusBar {
        id: String,
        text: String,
        tooltip: Option<String>,
        command: Option<String>,
        visible: bool,
        /// VS Code `StatusBarAlignment`: 1 = left, 2 = right.
        alignment: i32,
        /// Higher priority items are placed further left within their group.
        priority: i32,
        color: Option<String>,
        background_color: Option<String>,
        name: String,
        accessibility_information: Option<ExtAccessibilityInformation>,
        /// Language status severity: 0 information, 1 warning, 2 error.
        severity: i32,
        /// Whether a language status item is busy (renders a spinner).
        busy: bool,
    },
    /// Edits requested by `activeTextEditor.edit(...)`. Positions are 0-based
    /// line/character; `insert` has `start == end`.
ApplyEdits {
        request_id: i64,
        path: PathBuf,
        edits: Vec<ExtEdit>,
    },
    /// Result of `executeCommand` (including handler failures).
    CommandResult {
        request_id: i64,
        ok: bool,
        error: Option<String>,
        result: Option<Value>,
    },
    /// Output channel text (also used for extension `console.*` output).
Output { channel: String, text: String },
    /// Diagnostics published for a file through a `DiagnosticCollection`.
    /// An empty list clears the file's extension diagnostics.
Diagnostics {
        path: PathBuf,
        diagnostics: Vec<ExtDiagnostic>,
    },
    /// `workspace.getConfiguration(...).update(key, value)` request.
    /// `target`: 1 global (user), 2 workspace, 3 workspace folder. The
    /// workbench acknowledges it with [`ExtensionHost::ack_setting_update`]
    /// after persisting the setting and sending the refreshed settings
    /// snapshot back to the host.
SettingUpdate {
        request_id: i64,
        key: String,
        value: Value,
        target: Option<u8>,
    },
    /// `vscode.commands.executeCommand('setContext', key, value)`.
ContextKey { key: String, value: Value },
    /// The extension asked to open a document (`vscode.open`, `vscode.openWith`).
OpenDocument { path: PathBuf },
    /// `window.showTextDocument(...)`; the parent should activate the editor
    /// (optionally setting the selection/focus) and acknowledge with `ack`.
ShowDocument {
        request_id: i64,
        path: PathBuf,
        selection: Option<ExtSelection>,
        preserve_focus: bool,
        preview: bool,
        /// Requested editor view type from `vscode.openWith`; `None` uses the
        /// default editor, `"default"` forces the built-in text editor, and
        /// any other id opens that custom editor.
        view_type: Option<String>,
    },
    /// `TextDocument.save()` request.
SaveDocument { request_id: i64, path: PathBuf },
    /// `workspace.saveAll()` request for the listed paths.
SaveAll {
        request_id: i64,
        paths: Vec<PathBuf>,
    },
    /// `workspace.applyEdit(...)` request (text edits + file operations).
ApplyWorkspaceEdit {
        request_id: i64,
        edits: Vec<ExtWorkspaceTextEdit>,
        file_operations: Vec<ExtFileOperation>,
    },
    /// `env.clipboard.readText()`.
ClipboardRead { request_id: i64 },
    /// `env.clipboard.writeText(text)`.
ClipboardWrite { request_id: i64, text: String },
    /// `env.openExternal(uri)`; the parent opens the URI with the OS default
    /// application (or a file document inside bucode) and acknowledges.
OpenExternal { request_id: i64, uri: String },
    /// Output channel `show()` / `hide()`.
OutputShow {
        channel: String,
        preserve_focus: bool,
    },
    /// `window.createTerminal(...)`. `pty` is true for extension-controlled
    /// terminals created with `ExtensionTerminalOptions` (`options.pty`).
    TerminalCreate {
        id: i64,
        name: String,
        cwd: Option<PathBuf>,
        shell_path: Option<String>,
        shell_args: Vec<String>,
        env: std::collections::BTreeMap<String, String>,
        pty: bool,
    },
    /// `terminal.sendText(text, addNewline)`.
TerminalSendText {
        id: i64,
        text: String,
        add_newline: bool,
    },
TerminalShow { id: i64, preserve_focus: bool },
TerminalHide { id: i64 },
TerminalDispose { id: i64 },
    /// Extension pseudoterminal output (`Pseudoterminal.onDidWrite`).
    TerminalPtyWrite { id: i64, data: String },
    /// Extension pseudoterminal closed (`Pseudoterminal.onDidClose`) with an
    /// optional exit code.
    TerminalPtyExit { id: i64, code: Option<i32> },
    /// `vscode.debug.startDebugging(folder, nameOrConfiguration)`.
DebugStart {
        request_id: i64,
        name: Option<String>,
        configuration: Option<Value>,
        folder: Option<PathBuf>,
    },
    /// `vscode.debug.stopDebugging(session?)`.
DebugStop {
        request_id: i64,
        session_id: Option<String>,
    },
    /// `vscode.debug.addBreakpoints(breakpoints)`.
DebugAddBreakpoints {
        request_id: i64,
        breakpoints: Vec<ExtDebugBreakpoint>,
    },
    /// `vscode.debug.removeBreakpoints(breakpoints)`.
DebugRemoveBreakpoints {
        request_id: i64,
        breakpoints: Vec<ExtDebugBreakpoint>,
    },
    /// A `TreeDataProvider` registered for a contributed view.
TreeProvider { view_id: String },
    /// Tree data changed and the view should reload its roots.
TreeRefresh { view_id: String },
    /// Reply to `GetTreeChildren`.
TreeChildren {
        request_id: i64,
        view_id: String,
        parent: Option<String>,
        items: Vec<ExtTreeItem>,
        error: Option<String>,
    },
    /// A `window.createWebviewPanel` call.
WebviewCreated {
        panel_id: String,
        view_type: String,
        title: String,
    },
    /// `webview.html = ...` update.
WebviewUpdate { panel_id: String, html: String },
    /// `webview.postMessage(...)` delivered to the workbench.
WebviewPostMessage { panel_id: String, message: Value },
    /// `panel.reveal(...)`.
WebviewReveal { panel_id: String },
    /// Extension disposed its panel via `panel.dispose()`.
    WebviewDispose { panel_id: String },
    /// `webview.html = ...` update for a sidebar webview view.
    WebviewViewUpdate { view_id: String, html: String },
    /// `webview.postMessage(...)` from a sidebar webview view.
    WebviewViewPostMessage { view_id: String, message: Value },
    /// `webviewView.show(...)` asked to reveal a sidebar webview view.
    WebviewViewShow { view_id: String },
    /// `<viewId>.focus` asked to reveal and focus a contributed view.
    FocusView { view_id: String, preserve_focus: bool },
    /// `workbench.view.*` asked to reveal a view container.
    FocusViewContainer { container_id: String, preserve_focus: bool },
    /// Effective runtime language configuration registered by an extension
    /// through `vscode.languages.setLanguageConfiguration`. `configuration`
    /// is `None` when the last registration for the language was disposed.
    LanguageConfiguration {
        language_id: String,
        configuration: Option<Value>,
    },
    /// Reply to a `LanguageRequest`. `result` is normalized to the LSP JSON
    /// shape the workbench already parses (so LSP and extension providers
    /// share code). `matched` is false when no registered provider matched the
    /// document selector.
LanguageResponse {
        request_id: i64,
        kind: String,
        matched: bool,
        ok: bool,
        result: Value,
        error: Option<String>,
    },
    /// `workbench.action.chat.open` invoked by an extension.
    ChatOpen {
        query: Option<String>,
        is_partial_query: bool,
        preserve_input: bool,
        mode: Option<String>,
        previous_requests: Vec<ExtChatPreviousRequest>,
    },
    /// `vscode.editorChat.start` / `inlineChat.start` invoked by an extension.
    /// The workbench opens inline chat for the active document even when all
    /// optional fields are absent (VS Code `StartSessionAction` behavior).
    InlineChatStart {
        message: Option<String>,
        auto_send: bool,
        initial_range: Option<ExtRange>,
        initial_selection: Option<ExtSelection>,
        position: Option<ExtPosition>,
        attachments: Vec<String>,
    },
    /// Streaming part emitted by a chat participant.
    ChatPart {
        request_id: i64,
        part: ExtChatPart,
    },
    /// Followup suggestions returned by a chat participant.
    ChatFollowups {
        request_id: i64,
        items: Vec<ExtChatFollowup>,
    },
    /// A chat request finished.
    ChatDone {
        request_id: i64,
        ok: bool,
        error: Option<String>,
        cancelled: bool,
        metadata: Value,
    },
    /// `window.showInformationMessage` with action items; the parent resolves
    /// the extension's promise by sending [`ExtHostMessage::UiResponse`].
Notification {
        request_id: i64,
        level: String,
        text: String,
        items: Vec<String>,
    },
    /// `window.showQuickPick` request.
ShowQuickPick {
        request_id: i64,
        items: Vec<ExtQuickPickItem>,
        title: String,
        place_holder: String,
        can_pick_many: bool,
    },
    /// `window.showInputBox` request.
ShowInputBox {
        request_id: i64,
        title: String,
        prompt: String,
        place_holder: String,
        value: String,
        password: bool,
    },
    /// `window.createTerminal(...)` from an extension.
CreateTerminal {
        id: String,
        name: String,
        shell_path: Option<String>,
        shell_args: Vec<String>,
        cwd: Option<PathBuf>,
        env: HashMap<String, String>,
    },
    /// Snippet requested by `TextEditor.insertSnippet(...)`; expanded by the
    /// editor with active tab stops.
InsertSnippet {
        request_id: i64,
        path: PathBuf,
        snippet: String,
    },
    /// `vscode.tasks.executeTask(...)` request.
ExecuteTask {
        request_id: i64,
        execution_id: String,
        task: ExtTaskExecution,
    },
    /// Pseudo-terminal output from a `CustomExecution` task.
TaskOutput { execution_id: String, text: String },
    /// A `CustomExecution` pseudo-terminal fired `onDidClose`.
TaskClose {
        execution_id: String,
        exit_code: Option<i32>,
    },
    /// `TaskExecution.terminate()` requested by an extension.
TaskTerminate { execution_id: String },
    /// Result of an `executeTaskByName` request.
TaskByNameResult {
        request_id: i64,
        ok: bool,
        error: Option<String>,
    },
    /// `vscode.debug.activeDebugConsole.append`/`appendLine`.
DebugConsoleAppend {
        session_id: Option<String>,
        text: String,
        newline: bool,
    },
    /// Result of `ExtHostMessage::DebugProvideConfigurations`.
DebugProvideConfigurationsResult {
        request_id: i64,
        configurations: Option<Vec<Value>>,
        error: Option<String>,
    },
    /// Result of `ExtHostMessage::DebugResolveConfiguration` (`configuration`
    /// is `None` when a provider cancels the launch).
DebugResolveConfigurationResult {
        request_id: i64,
        configuration: Option<Value>,
        error: Option<String>,
    },
    /// Result of `ExtHostMessage::DebugAdapterDescriptor`.
DebugAdapterDescriptorResult {
        request_id: i64,
        descriptor: Option<Value>,
        error: Option<String>,
    },
    /// The Bun process exited (stdout closed and the child was reaped).
Exited { code: Option<i32> },
}

/// Standard VS Code extension directories on Linux/macOS, including
/// `VSCODE_EXTENSIONS` when set. Extensions contributed as plain VS Code
/// folders (`package.json` with `contributes.commands/themes/iconThemes`) can
/// therefore be used directly without repackaging.
pub fn vscode_extensions_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(extra) = std::env::var("VSCODE_EXTENSIONS") {
        for part in extra.split(':') {
            let part = part.trim();
            if !part.is_empty() {
                dirs.push(PathBuf::from(part));
            }
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(home) = home {
        for rel in [
            ".vscode/extensions",
            ".vscode-insiders/extensions",
            ".vscode-oss/extensions",
            ".vscode-server/extensions",
        ] {
            let dir = home.join(rel);
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// Read one newline-delimited line from `reader`, keeping at most `limit`
/// bytes. Oversized lines are drained through the next newline without
/// growing the buffer and reported as truncated so the byte stream stays in
/// sync. Returns `Ok(None)` at EOF with no pending bytes. Invalid UTF-8 is
/// replaced lossily instead of ending the read loop.
/// Truncate a log preview on a UTF-8 character boundary so a malformed
/// multi-megabyte host line cannot bloat the output panel.
fn log_preview(text: &str) -> String {
    if text.len() <= MAX_INVALID_EVENT_PREVIEW_BYTES {
        return text.to_string();
    }
    let mut end = MAX_INVALID_EVENT_PREVIEW_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn read_bounded_line(
    reader: &mut impl BufRead,
    limit: usize,
) -> io::Result<Option<(String, bool)>> {
    let mut bytes = Vec::new();
    let mut saw_any = false;
    let mut truncated = false;
    loop {
        let (consume, found_newline) = {
            let available = match reader.fill_buf() {
                Ok([]) => break,
                Ok(buf) => buf,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            };
            saw_any = true;
            let newline = available.iter().position(|&byte| byte == b'\n');
            let chunk_end = newline.unwrap_or(available.len());
            let chunk = &available[..chunk_end];
            if !truncated {
                let capacity = limit.saturating_sub(bytes.len());
                if chunk.len() > capacity {
                    bytes.extend_from_slice(&chunk[..capacity]);
                    truncated = true;
                } else {
                    bytes.extend_from_slice(chunk);
                }
            }
            (newline.map_or(available.len(), |pos| pos + 1), newline.is_some())
        };
        reader.consume(consume);
        if found_newline {
            break;
        }
        if consume == 0 {
            break;
        }
    }
    if !saw_any {
        return Ok(None);
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    let line = match String::from_utf8(bytes) {
        Ok(line) => line,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    };
    Ok(Some((line, truncated)))
}

/// Cloneable handle to a running extension host. All clones share one Bun
/// process; dropping the last clone kills and reaps it.
#[derive(Clone)]
pub struct ExtensionHost {
    inner: Arc<HostInner>,
}

struct HostInner {
    tx: Mutex<Option<SyncSender<String>>>,
    proc: Arc<ProcessState>,
    closed: AtomicBool,
    pid: Option<u32>,
    generation: u64,
}

/// Owns a freshly spawned child until [`ProcessState`] takes it over. Any
/// early error between `spawn` and host construction kills and detached-reaps
/// the child so a failed start never leaks a process or leaves a zombie.
struct SpawnGuard {
    child: Option<Child>,
}

impl SpawnGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    fn take(&mut self) -> Option<Child> {
        self.child.take()
    }
}

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            spawn_detached_child_reaper(child);
        }
    }
}

/// Kill (best effort) and wait for a child on a detached thread so callers on
/// the UI thread never block and no zombie is left behind.
fn spawn_detached_child_reaper(mut child: Child) {
    let _ = child.kill();
    // Keep the child in a shared slot so a rare thread-spawn failure can still
    // reap it synchronously instead of leaking a zombie.
    let slot = Arc::new(Mutex::new(Some(child)));
    let waiter = slot.clone();
    let spawned = thread::Builder::new()
        .name("bucode-exthost-reaper".into())
        .spawn(move || {
            let child = waiter.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(mut child) = child {
                let _ = child.wait();
            }
        });
    if spawned.is_err() {
        let child = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            let _ = child.wait();
        }
    }
}

impl std::fmt::Debug for ExtensionHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtensionHost")
            .field("pid", &self.inner.pid)
            .field("generation", &self.inner.generation)
            .field("closed", &self.inner.closed.load(Ordering::SeqCst))
            .finish()
    }
}

impl Drop for HostInner {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut tx) = self.tx.lock() {
            if let Some(tx) = tx.take() {
                // Best effort: ask the host to exit, then let dropping the
                // sender close stdin. Never block the dropping thread.
                if let Ok(line) = serde_json::to_string(&ExtHostMessage::Shutdown) {
                    let _ = tx.try_send(format!("{line}\n"));
                }
            }
        }
        if !self.proc.has_exited() {
            let proc = self.proc.clone();
            if thread::Builder::new()
                .name("bucode-exthost-drop-reaper".into())
                .spawn(move || {
                    // Let the writer flush shutdown and close stdin first,
                    // then force-kill any host that did not exit promptly.
                    if !proc.wait_exited(Duration::from_millis(1500)) {
                        proc.kill();
                        if !proc.wait_exited(Duration::from_millis(2000)) {
                            let _ = proc.reap();
                        }
                    }
                })
                .is_err()
            {
                // If no waiter thread can be spawned, kill immediately;
                // ProcessState::drop makes a final best-effort attempt when
                // the last Arc is released.
                self.proc.kill();
            }
        }
    }
}

impl ExtensionHost {
    /// Default extensions directories scanned when
    /// [`ExtensionHostOptions::extensions_dir`] is `None`: the per-user
    /// `<config>/extensions` directory and standard VS Code extension
    /// directories (so installed VS Code extensions/themes can be used
    /// directly). Workspace-local extension directories are intentionally
    /// excluded: a repository must not execute extension code just by being
    /// opened. Callers that have an explicit trust decision may add
    /// `<workspace>/.bucode/extensions` or `<workspace>/.vscode/extensions`
    /// through `extensions_dirs`.
    pub fn default_extensions_dirs(workspace_root: Option<&Path>) -> Vec<PathBuf> {
        let mut dirs = vec![crate::model::settings::config_dir().join("extensions")];
        if workspace_root.is_some() {
            dirs.extend(vscode_extensions_dirs());
        }
        dirs
    }

    /// Allocate a fresh extension-host generation id. Events are tagged with
    /// the generation of the host that produced them so a restarted host can
    /// ignore late events from an earlier/crashed process.
    pub fn next_generation() -> u64 {
        static NEXT_HOST_GENERATION: AtomicU64 = AtomicU64::new(1);
        NEXT_HOST_GENERATION.fetch_add(1, Ordering::Relaxed)
    }

    /// Generation id supplied to [`ExtensionHost::start_with_generation`].
    pub fn generation(&self) -> u64 {
        self.inner.generation
    }

    /// Spawn the Bun extension host and send the `init` handshake. Events are
    /// delivered on background threads through `on_event`.
    pub fn start(
        options: ExtensionHostOptions,
        on_event: Arc<dyn Fn(ExtHostEvent) + Send + Sync>,
    ) -> Result<ExtensionHost, String> {
        Self::start_with_generation(options, on_event, Self::next_generation())
    }

    /// Like [`ExtensionHost::start`], but tags the host with a caller-provided
    /// generation id so the workbench can discard stale events from an older
    /// process or a failed restart.
    pub fn start_with_generation(
        options: ExtensionHostOptions,
        on_event: Arc<dyn Fn(ExtHostEvent) + Send + Sync>,
        generation: u64,
    ) -> Result<ExtensionHost, String> {
        let scripts = extract_scripts(options.cache_dir.as_deref())?;

        let workspace_root = options
            .workspace_root
            .as_deref()
            .map(|root| absolutize(root, None));
        let extensions_dirs: Vec<PathBuf> = match (&options.extensions_dir, options.extensions_dirs.is_empty()) {
            (Some(dir), true) => vec![absolutize(dir, workspace_root.as_deref())],
            (Some(dir), false) => {
                let mut dirs = vec![absolutize(dir, workspace_root.as_deref())];
                dirs.extend(
                    options
                        .extensions_dirs
                        .iter()
                        .map(|d| absolutize(d, workspace_root.as_deref())),
                );
                dirs
            }
            (None, false) => options
                .extensions_dirs
                .iter()
                .map(|d| absolutize(d, workspace_root.as_deref()))
                .collect(),
            (None, true) => Self::default_extensions_dirs(workspace_root.as_deref())
                .into_iter()
                .map(|dir| absolutize(&dir, workspace_root.as_deref()))
                .collect(),
        };

        let bun = options
            .bun
            .clone()
            .filter(|b| !b.trim().is_empty())
            .unwrap_or_else(|| "bun".to_string());

        let mut cmd = Command::new(&bun);
        // Runtime auto-install would let extension module resolution trigger
        // network package downloads into the Bun cache (and can leave a
        // partially populated package that later fails). VS Code never
        // installs extension dependencies at runtime; keep the host offline.
        cmd.arg("--no-install").arg(&scripts.entry)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(root) = workspace_root.as_ref().filter(|root| root.is_dir()) {
            cmd.current_dir(root);
        }
        // Extension `require('vscode')` resolves to the extracted tiny
        // package under `<cache>/<hash>/node_modules/vscode`, whose index.js
        // re-exports the shim. Preserve any inherited NODE_PATH afterwards.
        let mut node_paths = vec![scripts.node_path.clone()];
        if let Some(existing) = std::env::var_os("NODE_PATH") {
            node_paths.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(&node_paths) {
            cmd.env("NODE_PATH", joined);
        } else {
            cmd.env("NODE_PATH", &scripts.node_path);
        }
        if std::env::var_os("VSCODE_NLS_CONFIG").is_none() {
            cmd.env("VSCODE_NLS_CONFIG", DEFAULT_NLS_CONFIG);
        }
        for (key, value) in &options.env {
            cmd.env(key, value);
        }

        let child = cmd.spawn().map_err(|e| {
            format!(
                "failed to start extension host with '{bun}' ({}): {e}",
                scripts.entry.display()
            )
        })?;
        let pid = child.id();
        let mut guard = SpawnGuard::new(child);
        let stdin = guard
            .child_mut()
            .and_then(|child| child.stdin.take())
            .ok_or("extension host has no stdin")?;
        let stdout = guard
            .child_mut()
            .and_then(|child| child.stdout.take())
            .ok_or("extension host has no stdout")?;
        let stderr = guard
            .child_mut()
            .and_then(|child| child.stderr.take());

        let (tx, rx) = mpsc::sync_channel::<String>(OUTBOUND_QUEUE_CAPACITY);
        let child = guard
            .take()
            .ok_or("extension host child process disappeared")?;
        let proc = Arc::new(ProcessState::new(child));

        // Writer thread: sole owner of the child's stdin.
        {
            let mut stdin = stdin;
            thread::Builder::new()
                .name("bucode-exthost-writer".into())
                .spawn(move || {
                    for line in rx {
                        // Messages are serialized with their trailing newline.
                        if stdin.write_all(line.as_bytes()).is_err() || stdin.flush().is_err() {
                            break;
                        }
                    }
                    // Dropping stdin closes the pipe, which also tells the
                    // host to exit.
                    drop(stdin);
                })
                .map_err(|e| format!("cannot spawn exthost writer thread: {e}"))?;
        }

        // Stderr thread: forward as log events.
        if let Some(stderr) = stderr {
            let callback = on_event.clone();
            let _ = thread::Builder::new()
                .name("bucode-exthost-stderr".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    loop {
                        match read_bounded_line(&mut reader, MAX_STDERR_LINE_BYTES) {
                            Ok(Some((mut line, truncated))) => {
                                if truncated {
                                    line.push_str(" ... [truncated]");
                                }
                                if line.trim().is_empty() {
                                    continue;
                                }
                                callback(ExtHostEvent::Log { message: line });
                            }
                            Ok(None) => break,
                            Err(err) => {
                                callback(ExtHostEvent::Log {
                                    message: format!("extension host stderr read error: {err}"),
                                });
                                break;
                            }
                        }
                    }
                });
        }

        // Reader thread: parse JSON lines, dispatch events, reap on EOF.
        {
            let callback = on_event;
            let proc_reader = proc.clone();
            thread::Builder::new()
                .name("bucode-exthost-reader".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    loop {
                        match read_bounded_line(&mut reader, MAX_HOST_LINE_BYTES) {
                            Ok(Some((line, truncated))) => {
                                if truncated {
                                    callback(ExtHostEvent::Log {
                                        message: format!(
                                            "dropped oversized extension host event line (limit {MAX_HOST_LINE_BYTES} bytes)"
                                        ),
                                    });
                                    continue;
                                }
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                let value: Value = match serde_json::from_str(trimmed) {
                                    Ok(value) => value,
                                    Err(err) => {
                                        callback(ExtHostEvent::Log {
                                            message: format!(
                                                "invalid event from extension host: {err}: {}",
                                                log_preview(trimmed)
                                            ),
                                        });
                                        continue;
                                    }
                                };
                                match parse_event(value) {
                                    Ok(Some(event)) => callback(event),
                                    Ok(None) => {}
                                    Err(err) => callback(ExtHostEvent::Log { message: err }),
                                }
                            }
                            Ok(None) => break,
                            Err(err) => {
                                callback(ExtHostEvent::Log {
                                    message: format!("extension host stdout read error: {err}"),
                                });
                                break;
                            }
                        }
                    }
                    let code = proc_reader.reap();
                    callback(ExtHostEvent::Exited { code });
                })
                .map_err(|e| format!("cannot spawn exthost reader thread: {e}"))?;
        }

        let host = ExtensionHost {
            inner: Arc::new(HostInner {
                tx: Mutex::new(Some(tx)),
                proc,
                closed: AtomicBool::new(false),
                pid: Some(pid),
                generation,
            }),
        };

        let storage_dir = options
            .storage_dir
            .as_deref()
            .map(|dir| absolutize(dir, workspace_root.as_deref()));
        let init = json!({
            "type": "init",
            "extensionsDirs": extensions_dirs
                .iter()
                .map(|dir| dir.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            "workspaceRoot": workspace_root
                .as_ref()
                .map(|root| root.to_string_lossy().into_owned()),
            "settings": options.settings,
            "disabledExtensions": options.disabled_extensions,
            "storageDir": storage_dir
                .as_ref()
                .map(|dir| dir.to_string_lossy().into_owned()),
            "themeKind": options.theme_kind,
            "workbench": options.workbench,
        });
        host.send_raw(&init);

        Ok(host)
    }

    /// Raw serialization/send escape hatch for the parent side.
    pub fn send(&self, msg: ExtHostMessage) -> bool {
        match serde_json::to_value(&msg) {
            Ok(value) => self.send_raw(&value),
            Err(err) => {
                let _ = err;
                false
            }
        }
    }

    fn send_raw(&self, value: &Value) -> bool {
        let mut line = match serde_json::to_string(value) {
            Ok(line) => line,
            Err(_) => return false,
        };
        line.push('\n');
        let guard = self.inner.tx.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(tx) => match tx.try_send(line) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => false,
            },
            None => false,
        }
    }

    /// Execute a contributed/registered command; `request_id` is echoed in
    /// [`ExtHostEvent::CommandResult`].
    pub fn execute_command(&self, command: &str, request_id: i64) -> bool {
        self.execute_command_with_args(command, Vec::new(), request_id)
    }

    /// Like [`ExtensionHost::execute_command`] with JavaScript arguments.
    pub fn execute_command_with_args(
        &self,
        command: &str,
        args: Vec<Value>,
        request_id: i64,
    ) -> bool {
        self.send(ExtHostMessage::ExecuteCommand {
            id: request_id,
            command: command.to_string(),
            args,
        })
    }

    pub fn did_open(
        &self,
        path: impl Into<PathBuf>,
        language_id: impl Into<String>,
        text: impl Into<String>,
        version: i64,
    ) -> bool {
        self.send(ExtHostMessage::DidOpen {
            path: path.into(),
            language_id: language_id.into(),
            text: text.into(),
            version,
        })
    }

    pub fn did_change(
        &self,
        path: impl Into<PathBuf>,
        text: impl Into<String>,
        version: i64,
    ) -> bool {
        self.send(ExtHostMessage::DidChange {
            path: path.into(),
            text: text.into(),
            version,
        })
    }

    pub fn did_change_incremental(
        &self,
        path: impl Into<PathBuf>,
        changes: Vec<ExtTextChange>,
        version: i64,
    ) -> bool {
        self.send(ExtHostMessage::DidChangeIncremental {
            path: path.into(),
            changes,
            version,
        })
    }

    pub fn did_save(&self, path: impl Into<PathBuf>) -> bool {
        self.send(ExtHostMessage::DidSave { path: path.into() })
    }

    /// Tell extensions that a document closed in the editor.
    pub fn did_close(&self, path: impl Into<PathBuf>) -> bool {
        self.send(ExtHostMessage::DidClose { path: path.into() })
    }

    /// Notify extensions of a workspace filesystem event (`create`, `change`,
    /// or `delete`).
    pub fn file_system_event(&self, kind: &str, path: &std::path::Path) -> bool {
        self.send(ExtHostMessage::FileSystemEvent {
            kind: kind.to_string(),
            path: path.to_path_buf(),
        })
    }

    pub fn set_active_editor(&self, editor: Option<ActiveEditorSnapshot>) -> bool {
        self.send(ExtHostMessage::SetActiveEditor { editor })
    }

    pub fn update_settings(&self, settings: Value) -> bool {
        self.send(ExtHostMessage::UpdateSettings { settings })
    }

    /// Acknowledge an [`ExtHostEvent::ApplyEdits`] request, resolving the
    /// extension's `edit()` promise.
    pub fn ack_edit(&self, request_id: i64, ok: bool) -> bool {
        self.send(ExtHostMessage::AckEdit {
            id: request_id,
            ok,
        })
    }

    /// Acknowledge an [`ExtHostEvent::SettingUpdate`] request, resolving or
    /// rejecting the extension's `Configuration.update()` promise.
    pub fn ack_setting_update(
        &self,
        request_id: i64,
        ok: bool,
        error: Option<String>,
    ) -> bool {
        self.send(ExtHostMessage::AckSettingUpdate {
            id: request_id,
            ok,
            error,
        })
    }

    /// Generic acknowledgement for host -> parent requests (show/save,
    /// clipboard, workspace edits, terminal/output).
    pub fn ack_request(&self, id: i64, ok: bool, error: Option<String>) -> bool {
        self.send(ExtHostMessage::Ack {
            id,
            ok,
            error,
            value: None,
        })
    }

    /// Like [`ExtensionHost::ack_request`] with a JSON result value.
    pub fn ack_request_value(
        &self,
        id: i64,
        ok: bool,
        error: Option<String>,
        value: Value,
    ) -> bool {
        self.send(ExtHostMessage::Ack {
            id,
            ok,
            error,
            value: Some(value),
        })
    }

    /// Ask a contributed `TreeDataProvider` for its root or child items.
    pub fn request_tree_children(
        &self,
        view_id: &str,
        parent: Option<&str>,
        request_id: i64,
    ) -> bool {
        self.send(ExtHostMessage::GetTreeChildren {
            id: request_id,
            view_id: view_id.to_string(),
            parent: parent.map(str::to_string),
        })
    }

    /// Respond to a host -> parent UI request (`showQuickPick`, `showInputBox`,
    /// message actions, open/save dialogs). `value` is the selected index,
    /// list of indexes, typed string/path, or `null` when cancelled.
    pub fn send_ui_response(&self, id: i64, value: Value) -> bool {
        self.send(ExtHostMessage::UiResponse { id, value })
    }

    /// Cancel an in-flight `window.withProgress` task started by an extension.
    pub fn cancel_progress(&self, id: i64) -> bool {
        self.send(ExtHostMessage::ProgressCancel { id })
    }

    /// Invoke a registered chat participant.
    pub fn send_chat_request(
        &self,
        id: i64,
        participant: &str,
        command: Option<&str>,
        prompt: &str,
    ) -> bool {
        self.send(ExtHostMessage::ChatRequest {
            id,
            participant: participant.to_string(),
            command: command.map(str::to_string),
            prompt: prompt.to_string(),
            location: None,
            editor_context: None,
        })
    }

    /// Invoke a registered chat participant with editor request context.
    pub fn send_chat_request_in_editor(
        &self,
        id: i64,
        participant: &str,
        command: Option<&str>,
        prompt: &str,
        editor_context: ExtChatEditorContext,
    ) -> bool {
        self.send(ExtHostMessage::ChatRequest {
            id,
            participant: participant.to_string(),
            command: command.map(str::to_string),
            prompt: prompt.to_string(),
            location: Some(4),
            editor_context: Some(editor_context),
        })
    }

    /// Request cancellation of an in-flight chat request.
    pub fn cancel_chat(&self, id: i64) -> bool {
        self.send(ExtHostMessage::ChatCancel { id })
    }

    /// Seed a participant's history with prior request/response turns.
    pub fn seed_chat_history(
        &self,
        participant: &str,
        requests: &[ExtChatPreviousRequest],
    ) -> bool {
        if requests.is_empty() {
            return true;
        }
        self.send(ExtHostMessage::ChatSeedHistory {
            participant: participant.to_string(),
            requests: requests.to_vec(),
        })
    }

    /// Notify extensions that the workbench color theme kind changed.
    pub fn set_theme_kind(&self, kind: &str) -> bool {
        self.send(ExtHostMessage::SetThemeKind {
            kind: kind.to_string(),
        })
    }

    /// Notify extensions that the editor log level changed.
    pub fn set_log_level(&self, level: u32) -> bool {
        self.send(ExtHostMessage::SetLogLevel { level })
    }

    /// Deliver a webview UI message to the extension's `onDidReceiveMessage`.
    pub fn webview_message(&self, panel_id: &str, message: Value) -> bool {
        self.send(ExtHostMessage::WebviewMessage {
            panel_id: panel_id.to_string(),
            message,
        })
    }

    /// Tell the extension that the user closed a webview panel.
    pub fn dispose_webview(&self, panel_id: &str) -> bool {
        self.send(ExtHostMessage::DisposeWebview {
            panel_id: panel_id.to_string(),
        })
    }

    /// Ask the host to resolve a contributed webview view through its
    /// `WebviewViewProvider`.
    pub fn resolve_webview_view(&self, view_id: &str) -> bool {
        self.send(ExtHostMessage::ResolveWebviewView {
            view_id: view_id.to_string(),
        })
    }

    /// Deliver a message from a sidebar webview view to the extension's
    /// `onDidReceiveMessage` listener.
    pub fn webview_view_message(&self, view_id: &str, message: Value) -> bool {
        self.send(ExtHostMessage::WebviewViewMessage {
            view_id: view_id.to_string(),
            message,
        })
    }

    /// Deliver a system-wide URI to registered `window.registerUriHandler`
    /// handlers.
    pub fn handle_uri(&self, uri: &str) -> bool {
        self.send(ExtHostMessage::HandleUri {
            uri: uri.to_string(),
        })
    }

    /// Restore a serialized webview panel through its registered serializer.
    pub fn restore_webview_panel(
        &self,
        panel_id: &str,
        view_type: &str,
        title: &str,
        state: Value,
    ) -> bool {
        self.send(ExtHostMessage::RestoreWebviewPanel {
            panel_id: panel_id.to_string(),
            view_type: view_type.to_string(),
            title: title.to_string(),
            state,
        })
    }

    /// Launch a terminal profile through its registered provider.
    pub fn launch_terminal_profile(&self, id: &str) -> bool {
        self.send(ExtHostMessage::LaunchTerminalProfile {
            id: id.to_string(),
        })
    }

    /// Open a custom editor panel through its registered provider.
    pub fn open_custom_editor(
        &self,
        panel_id: &str,
        view_type: &str,
        path: impl Into<PathBuf>,
        title: &str,
    ) -> bool {
        self.send(ExtHostMessage::OpenCustomEditor {
            panel_id: panel_id.to_string(),
            view_type: view_type.to_string(),
            path: path.into(),
            title: title.to_string(),
        })
    }

    /// Open an extension pseudoterminal with initial dimensions.
    pub fn terminal_pty_open(&self, id: i64, rows: u16, cols: u16) -> bool {
        self.send(ExtHostMessage::TerminalPtyOpen { id, rows, cols })
    }

    /// Deliver input to an extension pseudoterminal (user typing or VT reply).
    pub fn terminal_pty_input(&self, id: i64, data: impl Into<String>) -> bool {
        self.send(ExtHostMessage::TerminalPtyInput {
            id,
            data: data.into(),
        })
    }

    /// Notify an extension pseudoterminal that the terminal was resized.
    pub fn terminal_pty_resize(&self, id: i64, rows: u16, cols: u16) -> bool {
        self.send(ExtHostMessage::TerminalPtyResize { id, rows, cols })
    }

    /// Close an extension pseudoterminal from the workbench side.
    pub fn terminal_pty_close(&self, id: i64) -> bool {
        self.send(ExtHostMessage::TerminalPtyClose { id })
    }


    /// Resolve a host UI request (`showInformationMessage` action selection,
    /// QuickPick index, InputBox text, or null on cancel).
    pub fn respond_ui(&self, request_id: i64, value: Value) -> bool {
        self.send(ExtHostMessage::UiResponse {
            id: request_id,
            value,
        })
    }

    /// Acknowledge an [`ExtHostEvent::ExecuteTask`] request.
    pub fn ack_task(&self, request_id: i64, ok: bool, error: Option<String>) -> bool {
        self.send(ExtHostMessage::AckTask {
            id: request_id,
            ok,
            error,
        })
    }

    /// Tell the extension host that a task process finished.
    pub fn notify_task_ended(&self, execution_id: &str, exit_code: Option<i32>) -> bool {
        self.send(ExtHostMessage::TaskEnded {
            execution_id: execution_id.to_string(),
            exit_code,
        })
    }

    /// Forward terminal input to a `CustomExecution` pseudo-terminal.
    pub fn notify_task_input(&self, execution_id: &str, data: &str) -> bool {
        self.send(ExtHostMessage::TaskInput {
            execution_id: execution_id.to_string(),
            data: data.to_string(),
        })
    }

    /// Ask the extension host to execute a task provided by an extension task
    /// provider, matching by task label/name.
    pub fn execute_task_by_name(&self, name: &str, request_id: i64) -> bool {
        self.send(ExtHostMessage::ExecuteTaskByName {
            id: request_id,
            name: name.to_string(),
        })
    }

    /// Ask extension language providers for a document request. Positions are
    /// 0-based lines and UTF-16 character offsets. The reply arrives as
    /// [`ExtHostEvent::LanguageResponse`] with the same `id`.
    #[allow(clippy::too_many_arguments)]
    pub fn request_language(
        &self,
        request_id: i64,
        kind: &str,
        path: impl Into<PathBuf>,
        language_id: &str,
        line: u32,
        character: u32,
        end: Option<(u32, u32)>,
        context: Value,
    ) -> bool {
        let (end_line, end_character) = match end {
            Some((line, character)) => (Some(line), Some(character)),
            None => (None, None),
        };
        let trigger_kind = context.get("triggerKind").and_then(Value::as_u64).map(|v| v as u32);
        let trigger_character = context
            .get("triggerCharacter")
            .and_then(Value::as_str)
            .map(str::to_string);
        let new_name = context
            .get("newName")
            .and_then(Value::as_str)
            .map(str::to_string);
        self.send(ExtHostMessage::LanguageRequest {
            id: request_id,
            kind: kind.to_string(),
            path: path.into(),
            language_id: language_id.to_string(),
            line,
            character,
            end_line,
            end_character,
            trigger_kind,
            trigger_character,
            new_name,
            context,
        })
    }

    /// Like [`ExtensionHost::request_language`] with a document position and
    /// optional range for providers such as range formatting, signature help,
    /// inlay hints, folding ranges, code lenses and semantic tokens.
    pub fn request_language_in_range(
        &self,
        request_id: i64,
        kind: &str,
        path: &Path,
        language_id: &str,
        _version: i64,
        position: Option<ExtPosition>,
        range: Option<ExtRange>,
    ) -> bool {
        let (line, character) = position
            .map(|p| (p.line, p.character))
            .or_else(|| range.map(|r| (r.start.line, r.start.character)))
            .unwrap_or((0, 0));
        let end = range.map(|r| (r.end.line, r.end.character));
        self.request_language(
            request_id,
            kind,
            path.to_path_buf(),
            language_id,
            line,
            character,
            end,
            serde_json::json!({}),
        )
    }

    /// OS process id of the Bun host, if it was spawned.
    pub fn pid(&self) -> Option<u32> {
        self.inner.pid
    }

    /// Whether the host has not been shut down and has not exited yet.
    pub fn is_running(&self) -> bool {
        !self.inner.closed.load(Ordering::SeqCst) && !self.inner.proc.has_exited()
    }

    /// Gracefully stop the host: send `shutdown`, close stdin, then wait/kill
    /// on a background thread so callers on the UI thread never block.
    /// Idempotent. `Exited` is emitted by the reader thread once the process
    /// is reaped.
    pub fn shutdown(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(mut tx) = self.inner.tx.lock() {
            if let Some(tx) = tx.take() {
                if let Ok(line) = serde_json::to_string(&ExtHostMessage::Shutdown) {
                    let _ = tx.try_send(format!("{line}\n"));
                }
            }
        }
        let inner = self.inner.clone();
        let spawned = thread::Builder::new()
            .name("bucode-exthost-shutdown".into())
            .spawn(move || {
                if inner.proc.wait_exited(Duration::from_millis(1500)) {
                    return;
                }
                inner.proc.kill();
                if !inner.proc.wait_exited(Duration::from_millis(2000)) {
                    let _ = inner.proc.reap();
                }
            });
        if spawned.is_err() {
            // Without a waiter thread, at least make sure the child dies; the
            // reader thread reaps it when its pipe reaches EOF.
            self.inner.proc.kill();
        }
    }
}

// ---------------------------------------------------------------------------
// Process bookkeeping
// ---------------------------------------------------------------------------

struct ProcessState {
    child: Mutex<Option<Child>>,
    exit_code: Mutex<Option<Option<i32>>>,
    cv: Condvar,
}

impl Drop for ProcessState {
    fn drop(&mut self) {
        let child = self
            .child
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(child) = child {
            spawn_detached_child_reaper(child);
        }
    }
}

impl ProcessState {
    fn new(child: Child) -> Self {
        Self {
            child: Mutex::new(Some(child)),
            exit_code: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn has_exited(&self) -> bool {
        self.exit_code
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn kill(&self) {
        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
        }
    }

    /// Poll for and reap the child. The child mutex is only held around a
    /// non-blocking `try_wait` so concurrent `kill`/`shutdown` calls are never
    /// blocked behind a wait, and concurrent reap callers all observe the same
    /// recorded exit code.
    fn reap(&self) -> Option<i32> {
        loop {
            let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
            let Some(child) = guard.as_mut() else {
                let ec = self.exit_code.lock().unwrap_or_else(|e| e.into_inner());
                return ec.as_ref().copied().flatten();
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    let code = status.code();
                    let mut ec = self.exit_code.lock().unwrap_or_else(|e| e.into_inner());
                    if ec.is_none() {
                        *ec = Some(code);
                    }
                    self.cv.notify_all();
                    *guard = None;
                    return ec.as_ref().copied().flatten();
                }
                Ok(None) => {}
                Err(_) => {
                    // The child is no longer waitable (e.g. reaped elsewhere);
                    // record an unknown exit and stop polling instead of
                    // spinning forever.
                    let mut ec = self.exit_code.lock().unwrap_or_else(|e| e.into_inner());
                    if ec.is_none() {
                        *ec = Some(None);
                    }
                    self.cv.notify_all();
                    *guard = None;
                    return ec.as_ref().copied().flatten();
                }
            }
            drop(guard);
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_exited(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut ec = self.exit_code.lock().unwrap_or_else(|e| e.into_inner());
        while ec.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (guard, result) = self
                .cv
                .wait_timeout(ec, remaining)
                .unwrap_or_else(|e| e.into_inner());
            ec = guard;
            if result.timed_out() && ec.is_none() {
                return false;
            }
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Embedded script extraction
// ---------------------------------------------------------------------------

struct ExtractedScripts {
    entry: PathBuf,
    node_path: PathBuf,
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn fnv1a64(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x100000001b3);
    }
    *hash ^= 0xff;
    *hash = hash.wrapping_mul(0x100000001b3);
}

fn scripts_hash() -> String {
    let mut hash = 0xcbf29ce484222325u64;
    fnv1a64(&mut hash, b"bucode-exthost-v2");
    fnv1a64(&mut hash, HOST_JS.as_bytes());
    fnv1a64(&mut hash, SHIM_JS.as_bytes());
    fnv1a64(&mut hash, SHIM_DEBUG_JS.as_bytes());
    fnv1a64(&mut hash, SHIM_LM_JS.as_bytes());
    fnv1a64(&mut hash, SHIM_PACKAGE_JSON.as_bytes());
    fnv1a64(&mut hash, SHIM_INDEX_JS.as_bytes());
    fnv1a64(&mut hash, PRODUCT_JSON.as_bytes());
    fnv1a64(&mut hash, APP_BOOTSTRAP_JS.as_bytes());
    fnv1a64(&mut hash, APP_OUT_PACKAGE_JSON.as_bytes());
    fnv1a64(&mut hash, APP_MAIN_JS.as_bytes());
    fnv1a64(&mut hash, APP_WORKBENCH_DESKTOP_JS.as_bytes());
    fnv1a64(&mut hash, APP_WORKBENCH_DESKTOP_CSS.as_bytes());
    fnv1a64(&mut hash, APP_WORKBENCH_HTML.as_bytes());
    format!("{hash:016x}")
}

fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn getuid() -> u32;
        }
        // SAFETY: `getuid` has no preconditions and cannot fail.
        unsafe { getuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

fn default_cache_root() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("bucode").join("exthost");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home)
                .join(".cache")
                .join("bucode")
                .join("exthost");
        }
    }
    // Never fall back to a shared fixed path in the world-writable temp dir.
    std::env::temp_dir().join(format!("bucode-exthost-cache-{}", current_uid()))
}

fn validate_private_dir(path: &Path, meta: &std::fs::Metadata, uid: u32) -> Result<(), String> {
    if meta.file_type().is_symlink() {
        return Err(format!(
            "refusing symlink extension host cache directory {}",
            path.display()
        ));
    }
    if !meta.is_dir() {
        return Err(format!(
            "extension host cache path {} is not a directory",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.uid() != uid {
            return Err(format!(
                "extension host cache directory {} is owned by uid {}, expected {}",
                path.display(),
                meta.uid(),
                uid
            ));
        }
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| format!("chmod {}: {e}", path.display()))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = uid;
    }
    Ok(())
}

/// Ensure `path` is a real directory owned by the current user with private
/// (0700) permissions, creating it if needed. Symlinks are rejected rather
/// than followed so another user cannot redirect script extraction.
fn ensure_private_dir(path: &Path) -> Result<(), String> {
    let uid = current_uid();
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(path)
                .map_err(|e| format!("create {}: {e}", path.display()))?;
            std::fs::symlink_metadata(path)
                .map_err(|e| format!("stat {}: {e}", path.display()))?
        }
        Err(err) => return Err(format!("stat {}: {err}", path.display())),
    };
    validate_private_dir(path, &meta, uid)
}

fn private_temp_options() -> std::fs::OpenOptions {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

fn write_if_changed(path: &Path, contents: &str) -> Result<(), String> {
    let uid = current_uid();
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!("refusing symlink {}", path.display()));
            }
            if !meta.file_type().is_file() {
                return Err(format!("refusing non-regular file {}", path.display()));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                if meta.uid() != uid {
                    return Err(format!(
                        "refusing cache file {} owned by uid {}, expected {}",
                        path.display(),
                        meta.uid(),
                        uid
                    ));
                }
                if meta.mode() & 0o022 != 0 {
                    return Err(format!(
                        "refusing group/world-writable cache file {}",
                        path.display()
                    ));
                }
                if meta.mode() & 0o077 != 0 {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                        .map_err(|e| format!("chmod {}: {e}", path.display()))?;
                }
            }
            if let Ok(existing) = std::fs::read_to_string(path) {
                if existing == contents {
                    return Ok(());
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(format!("stat {}: {err}", path.display())),
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "script".into());
    let mut last_err = None;
    for _ in 0..16 {
        let counter = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(
            ".{file_name}.tmp-{}-{counter}",
            std::process::id()
        ));
        let mut file = match private_temp_options().open(&tmp) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(format!("create {}: {err}", tmp.display()));
                continue;
            }
            Err(err) => {
                last_err = Some(format!("create {}: {err}", tmp.display()));
                break;
            }
        };
        let write_result = file
            .write_all(contents.as_bytes())
            .and_then(|_| file.flush());
        drop(file);
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("write {}: {err}", tmp.display()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The mode passed to open is masked by umask; force 0600 exactly.
            if let Err(err) =
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("chmod {}: {err}", tmp.display()));
            }
        }
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            // Another process/thread may have won the race with identical
            // content; that is fine.
            if let Ok(existing) = std::fs::read_to_string(path) {
                if existing == contents {
                    return Ok(());
                }
            }
            return Err(format!("rename {}: {err}", path.display()));
        }
        return Ok(());
    }
    Err(last_err.unwrap_or_else(|| format!("cannot create temporary file for {}", path.display())))
}

fn extract_scripts(cache_override: Option<&Path>) -> Result<ExtractedScripts, String> {
    let hash = scripts_hash();
    let root = cache_override
        .map(PathBuf::from)
        .unwrap_or_else(default_cache_root);
    ensure_private_dir(&root)?;
    let dir = root.join(&hash);
    ensure_private_dir(&dir)?;
    let node_path = dir.join("node_modules");
    ensure_private_dir(&node_path)?;
    let shim_pkg = node_path.join("vscode");
    ensure_private_dir(&shim_pkg)?;
    let app_root = dir.join("app");
    let app_out = app_root.join("out");
    let app_vs = app_out.join("vs");
    let app_workbench = app_vs.join("workbench");
    let app_code = app_vs.join("code");
    let app_electron_browser = app_code.join("electron-browser");
    let app_code_workbench = app_electron_browser.join("workbench");
    for path in [
        app_root.as_path(),
        app_out.as_path(),
        app_vs.as_path(),
        app_workbench.as_path(),
        app_code.as_path(),
        app_electron_browser.as_path(),
        app_code_workbench.as_path(),
    ] {
        ensure_private_dir(path)?;
    }
    write_if_changed(&dir.join("host.js"), HOST_JS)?;
    write_if_changed(&dir.join("vscode-shim.js"), SHIM_JS)?;
    write_if_changed(&dir.join("vscode-shim-debug.js"), SHIM_DEBUG_JS)?;
    write_if_changed(&dir.join("vscode-shim-lm.js"), SHIM_LM_JS)?;
    write_if_changed(&shim_pkg.join("package.json"), SHIM_PACKAGE_JSON)?;
    write_if_changed(&shim_pkg.join("index.js"), SHIM_INDEX_JS)?;
    write_if_changed(&app_root.join("product.json"), PRODUCT_JSON)?;
    write_if_changed(&app_out.join("package.json"), APP_OUT_PACKAGE_JSON)?;
    write_if_changed(&app_out.join("bootstrap-fork.js"), APP_BOOTSTRAP_JS)?;
    write_if_changed(&app_out.join("main.js"), APP_MAIN_JS)?;
    write_if_changed(
        &app_workbench.join("workbench.desktop.main.js"),
        APP_WORKBENCH_DESKTOP_JS,
    )?;
    write_if_changed(
        &app_workbench.join("workbench.desktop.main.css"),
        APP_WORKBENCH_DESKTOP_CSS,
    )?;
    write_if_changed(
        &app_code_workbench.join("workbench.html"),
        APP_WORKBENCH_HTML,
    )?;
    Ok(ExtractedScripts {
        entry: app_out.join("bootstrap-fork.js"),
        node_path,
    })
}

fn absolutize(path: &Path, base: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if let Some(base) = base {
        return base.join(path);
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

// ---------------------------------------------------------------------------
// Event parsing
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RawReady {
    #[serde(default)]
    extensions: Vec<ExtensionInfo>,
    #[serde(default)]
    commands: Vec<CommandContribution>,
}

#[derive(Deserialize)]
struct RawLog {
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct RawExtensionFailed {
    #[serde(default)]
    id: String,
    #[serde(default)]
    error: String,
}

#[derive(Deserialize)]
struct RawMessage {
    #[serde(default)]
    level: String,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNotification {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    level: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    items: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawShowQuickPick {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    items: Vec<ExtQuickPickItem>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    place_holder: String,
    #[serde(default)]
    can_pick_many: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawShowInputBox {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    place_holder: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    password: bool,
}

fn default_status_bar_alignment() -> i32 {
    1
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStatusBar {
    #[serde(default)]
    id: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    tooltip: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    visible: bool,
    #[serde(default = "default_status_bar_alignment")]
    alignment: i32,
    #[serde(default)]
    priority: i32,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    background_color: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    accessibility_information: Option<ExtAccessibilityInformation>,
    #[serde(default)]
    severity: i32,
    #[serde(default)]
    busy: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCreateTerminal {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    shell_path: Option<String>,
    #[serde(default)]
    shell_args: Vec<String>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    env: HashMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawApplyEdits {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    path: PathBuf,
    #[serde(default)]
    edits: Vec<ExtEdit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawApplySnippet {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    path: PathBuf,
    #[serde(default)]
    snippet: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawExecuteTask {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    execution_id: String,
    #[serde(default)]
    task: ExtTaskExecution,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTaskOutput {
    #[serde(default)]
    execution_id: String,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTaskClose {
    #[serde(default)]
    execution_id: String,
    #[serde(default)]
    exit_code: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTaskTerminate {
    #[serde(default)]
    execution_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTaskByNameResult {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCommandResult {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    result: Option<Value>,
}

#[derive(Deserialize)]
struct RawOutput {
    #[serde(default = "default_output_channel")]
    channel: String,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
struct RawDiagnostics {
    #[serde(default)]
    path: PathBuf,
    #[serde(default)]
    diagnostics: Vec<ExtDiagnostic>,
}

#[derive(Deserialize)]
struct RawContextKey {
    #[serde(default)]
    key: String,
    #[serde(default)]
    value: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSettingUpdate {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    key: String,
    #[serde(default)]
    value: Value,
    #[serde(default)]
    target: Option<u8>,
}

impl RawSettingUpdate {
    fn validated_target(&self) -> Result<Option<u8>, u8> {
        match self.target {
            None => Ok(None),
            Some(target) if (1..=3).contains(&target) => Ok(Some(target)),
            Some(target) => Err(target),
        }
    }
}

#[derive(Deserialize)]
struct RawOpenDocument {
    #[serde(default)]
    path: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawShowDocument {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    path: PathBuf,
    #[serde(default)]
    selection: Option<ExtSelection>,
    #[serde(default)]
    preserve_focus: bool,
    #[serde(default)]
    preview: bool,
    #[serde(default)]
    view_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSaveDocument {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    path: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSaveAll {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    paths: Vec<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawApplyWorkspaceEdit {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    edits: Vec<ExtWorkspaceTextEdit>,
    #[serde(default, rename = "fileOperations")]
    file_operations: Vec<ExtFileOperation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawClipboardRead {
    #[serde(default)]
    request_id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawClipboardWrite {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOpenExternal {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    uri: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOutputShow {
    #[serde(default)]
    channel: String,
    #[serde(default)]
    preserve_focus: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTerminalCreate {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    shell_path: Option<String>,
    #[serde(default)]
    shell_args: Vec<String>,
    #[serde(default)]
    env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pty: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTerminalPtyWrite {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    data: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTerminalPtyExit {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    code: Option<i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTerminalSendText {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    text: String,
    #[serde(default = "default_true")]
    add_newline: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTerminalShow {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    preserve_focus: bool,
}

#[derive(Deserialize)]
struct RawTerminalId {
    #[serde(default)]
    id: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDebugStart {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    configuration: Option<Value>,
    #[serde(default)]
    folder: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDebugStop {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDebugConsoleAppend {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    newline: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDebugProvideConfigurationsResult {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    configurations: Option<Vec<Value>>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDebugResolveConfigurationResult {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    configuration: Option<Value>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDebugAdapterDescriptorResult {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    descriptor: Option<Value>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDebugBreakpoints {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    breakpoints: Vec<ExtDebugBreakpoint>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawViewEvent {
    #[serde(default)]
    view_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTreeChildren {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    view_id: String,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    items: Vec<ExtTreeItem>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTreeError {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    view_id: String,
    #[serde(default)]
    error: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWebviewCreated {
    #[serde(default)]
    panel_id: String,
    #[serde(default)]
    view_type: String,
    #[serde(default)]
    title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWebviewUpdate {
    #[serde(default)]
    panel_id: String,
    #[serde(default)]
    html: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWebviewPostMessage {
    #[serde(default)]
    panel_id: String,
    #[serde(default)]
    message: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawUiRequest {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    placeholder: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    password: bool,
    #[serde(default)]
    can_pick_many: bool,
    #[serde(default)]
    validation_message: Option<String>,
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    items: Vec<ExtUiItem>,
    #[serde(default)]
    options: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawProgressStart {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    location: String,
    #[serde(default)]
    cancellable: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawProgressUpdate {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    value: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWebviewPanel {
    #[serde(default)]
    panel_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWebviewViewUpdate {
    #[serde(default)]
    view_id: String,
    #[serde(default)]
    html: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWebviewViewPostMessage {
    #[serde(default)]
    view_id: String,
    #[serde(default)]
    message: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWebviewViewEvent {
    #[serde(default)]
    view_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFocusView {
    #[serde(default)]
    view_id: String,
    #[serde(default)]
    preserve_focus: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFocusViewContainer {
    #[serde(default)]
    container_id: String,
    #[serde(default)]
    preserve_focus: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLanguageConfiguration {
    #[serde(default)]
    language_id: String,
    #[serde(default)]
    configuration: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLanguageResponse {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    matched: bool,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChatOpen {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    is_partial_query: bool,
    #[serde(default)]
    preserve_input: bool,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    previous_requests: Vec<ExtChatPreviousRequest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawInlineChatStart {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    auto_send: bool,
    #[serde(default)]
    initial_range: Option<ExtRange>,
    #[serde(default)]
    initial_selection: Option<ExtSelection>,
    #[serde(default)]
    position: Option<ExtPosition>,
    #[serde(default)]
    attachments: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChatPart {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    part: ExtChatPart,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChatFollowups {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    items: Vec<ExtChatFollowup>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawChatDone {
    #[serde(default)]
    request_id: i64,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    cancelled: bool,
    #[serde(default)]
    metadata: Value,
}

fn default_output_channel() -> String {
    "Extension Host".to_string()
}

/// Returns true when `value` is a file URI or an absolute file path. Chat edit
/// parts must never target untitled, virtual, or remote schemes.
fn is_chat_file_target(value: &str) -> bool {
    if value.is_empty() || value.contains('\0') {
        return false;
    }
    if let Some(colon) = value.find(':') {
        let scheme = &value[..colon];
        let looks_like_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if looks_like_scheme {
            if !scheme.eq_ignore_ascii_case("file") {
                return false;
            }
            let rest = &value[colon + 1..];
            return rest.starts_with("//") || rest.starts_with('/');
        }
    }
    Path::new(value).is_absolute()
}

fn chat_path_within_bounds(path: &Path) -> bool {
    let text = path.to_string_lossy();
    !text.is_empty()
        && text.len() <= MAX_CHAT_PART_PATH_BYTES
        && !text.contains('\0')
        && path.is_absolute()
}

fn chat_range_within_bounds(start: ExtPosition, end: ExtPosition) -> bool {
    (start.line, start.character) <= (end.line, end.character)
}

/// Validates untrusted chat edit parts at the wire boundary. Oversized or
/// malformed edit parts are dropped whole instead of truncating the edit list.
fn chat_part_within_bounds(part: &ExtChatPart) -> bool {
    if part.edits.len() > MAX_CHAT_PART_EDITS
        || part.file_operations.len() > MAX_CHAT_PART_FILE_OPS
    {
        return false;
    }
    let is_edit_kind = matches!(part.kind.as_str(), "textEdit" | "workspaceEdit");
    if !is_edit_kind {
        // Only edit parts may carry edits or file operations; reject anything
        // else so non-edit renderers never observe unexpected edit payloads.
        return part.edits.is_empty() && part.file_operations.is_empty();
    }
    if part.kind == "textEdit" {
        let Some(uri) = part.uri.as_deref() else {
            return false;
        };
        if uri.len() > MAX_CHAT_PART_EDIT_URI_BYTES || !is_chat_file_target(uri) {
            return false;
        }
    }
    let mut text_bytes = 0usize;
    for edit in &part.edits {
        if !chat_path_within_bounds(&edit.path) {
            return false;
        }
        if !chat_range_within_bounds(edit.start, edit.end) {
            return false;
        }
        text_bytes = text_bytes.saturating_add(edit.text.len());
        if text_bytes > MAX_CHAT_PART_EDIT_TEXT_BYTES {
            return false;
        }
    }
    for operation in &part.file_operations {
        let valid = match operation {
            ExtFileOperation::Create { path, .. } => chat_path_within_bounds(path),
            ExtFileOperation::Delete { path, .. } => chat_path_within_bounds(path),
            ExtFileOperation::Rename {
                old_path, new_path, ..
            } => chat_path_within_bounds(old_path) && chat_path_within_bounds(new_path),
        };
        if !valid {
            return false;
        }
    }
    true
}

fn parse_event(value: Value) -> Result<Option<ExtHostEvent>, String> {
    let kind = match value.get("type").and_then(Value::as_str) {
        Some(kind) => kind.to_string(),
        None => return Ok(None),
    };
    let event = match kind.as_str() {
        "ready" => {
            let raw: RawReady =
                serde_json::from_value(value).map_err(|e| format!("bad ready event: {e}"))?;
            ExtHostEvent::Ready {
                extensions: raw.extensions,
                commands: raw.commands,
            }
        }
        "extensionFailed" => {
            let raw: RawExtensionFailed = serde_json::from_value(value)
                .map_err(|e| format!("bad extensionFailed event: {e}"))?;
            ExtHostEvent::ExtensionFailed {
                id: raw.id,
                error: raw.error,
            }
        }
        "log" => {
            let raw: RawLog =
                serde_json::from_value(value).map_err(|e| format!("bad log event: {e}"))?;
            ExtHostEvent::Log {
                message: raw.message,
            }
        }
        "message" => {
            let raw: RawMessage =
                serde_json::from_value(value).map_err(|e| format!("bad message event: {e}"))?;
            ExtHostEvent::Message {
                level: raw.level,
                text: raw.text,
            }
        }
        "uiRequest" => {
            let raw: RawUiRequest =
                serde_json::from_value(value).map_err(|e| format!("bad uiRequest event: {e}"))?;
            ExtHostEvent::UiRequest {
                request_id: raw.request_id,
                kind: raw.kind,
                title: raw.title,
                message: raw.message,
                prompt: raw.prompt,
                placeholder: raw.placeholder,
                value: raw.value,
                password: raw.password,
                can_pick_many: raw.can_pick_many,
                validation_message: raw.validation_message,
                level: raw.level,
                items: raw.items,
                options: raw.options,
            }
        }
        "progressStart" => {
            let raw: RawProgressStart = serde_json::from_value(value)
                .map_err(|e| format!("bad progressStart event: {e}"))?;
            ExtHostEvent::ProgressStart {
                request_id: raw.request_id,
                title: raw.title,
                location: raw.location,
                cancellable: raw.cancellable,
            }
        }
        "progressUpdate" => {
            let raw: RawProgressUpdate = serde_json::from_value(value)
                .map_err(|e| format!("bad progressUpdate event: {e}"))?;
            ExtHostEvent::ProgressUpdate {
                request_id: raw.request_id,
                message: raw.message,
                value: raw.value,
            }
        }
        "progressEnd" => {
            let raw: RawProgressStart =
                serde_json::from_value(value).map_err(|e| format!("bad progressEnd event: {e}"))?;
            ExtHostEvent::ProgressEnd {
                request_id: raw.request_id,
            }
        }
        "notification" => {
            let raw: RawNotification = serde_json::from_value(value)
                .map_err(|e| format!("bad notification event: {e}"))?;
            ExtHostEvent::Notification {
                request_id: raw.request_id,
                level: raw.level,
                text: raw.text,
                items: raw.items,
            }
        }
        "showQuickPick" => {
            let raw: RawShowQuickPick = serde_json::from_value(value)
                .map_err(|e| format!("bad showQuickPick event: {e}"))?;
            ExtHostEvent::ShowQuickPick {
                request_id: raw.request_id,
                items: raw.items,
                title: raw.title,
                place_holder: raw.place_holder,
                can_pick_many: raw.can_pick_many,
            }
        }
        "showInputBox" => {
            let raw: RawShowInputBox = serde_json::from_value(value)
                .map_err(|e| format!("bad showInputBox event: {e}"))?;
            ExtHostEvent::ShowInputBox {
                request_id: raw.request_id,
                title: raw.title,
                prompt: raw.prompt,
                place_holder: raw.place_holder,
                value: raw.value,
                password: raw.password,
            }
        }
        "statusBar" => {
            let raw: RawStatusBar =
                serde_json::from_value(value).map_err(|e| format!("bad statusBar event: {e}"))?;
            ExtHostEvent::StatusBar {
                id: raw.id,
                text: raw.text,
                tooltip: raw.tooltip,
                command: raw.command,
                visible: raw.visible,
                alignment: if raw.alignment == 2 { 2 } else { 1 },
                priority: raw.priority,
                color: raw.color,
                background_color: raw.background_color,
                name: raw.name,
                accessibility_information: raw.accessibility_information,
                severity: raw.severity.clamp(0, 2),
                busy: raw.busy,
            }
        }
        "createTerminal" => {
            let raw: RawCreateTerminal = serde_json::from_value(value)
                .map_err(|e| format!("bad createTerminal event: {e}"))?;
            ExtHostEvent::CreateTerminal {
                id: raw.id,
                name: raw.name,
                shell_path: raw.shell_path,
                shell_args: raw.shell_args,
                cwd: raw.cwd,
                env: raw.env,
            }
        }
        "applyEdits" => {
            let raw: RawApplyEdits =
                serde_json::from_value(value).map_err(|e| format!("bad applyEdits event: {e}"))?;
            ExtHostEvent::ApplyEdits {
                request_id: raw.request_id,
                path: raw.path,
                edits: raw.edits,
            }
        }
        "applySnippet" => {
            let raw: RawApplySnippet = serde_json::from_value(value)
                .map_err(|e| format!("bad applySnippet event: {e}"))?;
            ExtHostEvent::InsertSnippet {
                request_id: raw.request_id,
                path: raw.path,
                snippet: raw.snippet,
            }
        }
        "executeTask" => {
            let raw: RawExecuteTask = serde_json::from_value(value)
                .map_err(|e| format!("bad executeTask event: {e}"))?;
            ExtHostEvent::ExecuteTask {
                request_id: raw.request_id,
                execution_id: raw.execution_id,
                task: raw.task,
            }
        }
        "taskOutput" => {
            let raw: RawTaskOutput = serde_json::from_value(value)
                .map_err(|e| format!("bad taskOutput event: {e}"))?;
            ExtHostEvent::TaskOutput {
                execution_id: raw.execution_id,
                text: raw.text,
            }
        }
        "taskClose" => {
            let raw: RawTaskClose = serde_json::from_value(value)
                .map_err(|e| format!("bad taskClose event: {e}"))?;
            ExtHostEvent::TaskClose {
                execution_id: raw.execution_id,
                exit_code: raw.exit_code,
            }
        }
        "taskTerminate" => {
            let raw: RawTaskTerminate = serde_json::from_value(value)
                .map_err(|e| format!("bad taskTerminate event: {e}"))?;
            ExtHostEvent::TaskTerminate {
                execution_id: raw.execution_id,
            }
        }
        "taskByNameResult" => {
            let raw: RawTaskByNameResult = serde_json::from_value(value)
                .map_err(|e| format!("bad taskByNameResult event: {e}"))?;
            ExtHostEvent::TaskByNameResult {
                request_id: raw.request_id,
                ok: raw.ok,
                error: raw.error,
            }
        }
        "commandResult" => {
            let raw: RawCommandResult = serde_json::from_value(value)
                .map_err(|e| format!("bad commandResult event: {e}"))?;
            ExtHostEvent::CommandResult {
                request_id: raw.request_id,
                ok: raw.ok,
                error: raw.error,
                result: raw.result,
            }
        }
        "output" => {
            let raw: RawOutput =
                serde_json::from_value(value).map_err(|e| format!("bad output event: {e}"))?;
            ExtHostEvent::Output {
                channel: raw.channel,
                text: raw.text,
            }
        }
        "diagnostics" => {
            let raw: RawDiagnostics =
                serde_json::from_value(value).map_err(|e| format!("bad diagnostics event: {e}"))?;
            ExtHostEvent::Diagnostics {
                path: raw.path,
                diagnostics: raw.diagnostics,
            }
        }
        "settingUpdate" => {
            let raw: RawSettingUpdate =
                serde_json::from_value(value).map_err(|e| format!("bad settingUpdate event: {e}"))?;
            let target = raw.validated_target().map_err(|target| {
                format!("bad settingUpdate event: invalid configuration target {target}")
            })?;
            ExtHostEvent::SettingUpdate {
                request_id: raw.request_id,
                key: raw.key,
                value: raw.value,
                target,
            }
        }
        "openDocument" => {
            let raw: RawOpenDocument =
                serde_json::from_value(value).map_err(|e| format!("bad openDocument event: {e}"))?;
            ExtHostEvent::OpenDocument { path: raw.path }
        }
        "showDocument" => {
            let raw: RawShowDocument =
                serde_json::from_value(value).map_err(|e| format!("bad showDocument event: {e}"))?;
            let view_type = raw
                .view_type
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty() && value.len() <= 256)
                .map(str::to_string);
            ExtHostEvent::ShowDocument {
                request_id: raw.request_id,
                path: raw.path,
                selection: raw.selection,
                preserve_focus: raw.preserve_focus,
                preview: raw.preview,
                view_type,
            }
        }
        "saveDocument" => {
            let raw: RawSaveDocument =
                serde_json::from_value(value).map_err(|e| format!("bad saveDocument event: {e}"))?;
            ExtHostEvent::SaveDocument {
                request_id: raw.request_id,
                path: raw.path,
            }
        }
        "saveAll" => {
            let raw: RawSaveAll =
                serde_json::from_value(value).map_err(|e| format!("bad saveAll event: {e}"))?;
            ExtHostEvent::SaveAll {
                request_id: raw.request_id,
                paths: raw.paths,
            }
        }
        "applyWorkspaceEdit" => {
            let raw: RawApplyWorkspaceEdit = serde_json::from_value(value)
                .map_err(|e| format!("bad applyWorkspaceEdit event: {e}"))?;
            ExtHostEvent::ApplyWorkspaceEdit {
                request_id: raw.request_id,
                edits: raw.edits,
                file_operations: raw.file_operations,
            }
        }
        "clipboardRead" => {
            let raw: RawClipboardRead = serde_json::from_value(value)
                .map_err(|e| format!("bad clipboardRead event: {e}"))?;
            ExtHostEvent::ClipboardRead {
                request_id: raw.request_id,
            }
        }
        "clipboardWrite" => {
            let raw: RawClipboardWrite = serde_json::from_value(value)
                .map_err(|e| format!("bad clipboardWrite event: {e}"))?;
            ExtHostEvent::ClipboardWrite {
                request_id: raw.request_id,
                text: raw.text,
            }
        }
        "openExternal" => {
            let raw: RawOpenExternal = serde_json::from_value(value)
                .map_err(|e| format!("bad openExternal event: {e}"))?;
            ExtHostEvent::OpenExternal {
                request_id: raw.request_id,
                uri: raw.uri,
            }
        }
        "outputShow" => {
            let raw: RawOutputShow =
                serde_json::from_value(value).map_err(|e| format!("bad outputShow event: {e}"))?;
            ExtHostEvent::OutputShow {
                channel: raw.channel,
                preserve_focus: raw.preserve_focus,
            }
        }
        "terminalCreate" => {
            let raw: RawTerminalCreate = serde_json::from_value(value)
                .map_err(|e| format!("bad terminalCreate event: {e}"))?;
            ExtHostEvent::TerminalCreate {
                id: raw.id,
                name: raw.name,
                cwd: raw.cwd,
                shell_path: raw.shell_path,
                shell_args: raw.shell_args,
                env: raw.env,
                pty: raw.pty,
            }
        }
        "terminalSendText" => {
            let raw: RawTerminalSendText = serde_json::from_value(value)
                .map_err(|e| format!("bad terminalSendText event: {e}"))?;
            ExtHostEvent::TerminalSendText {
                id: raw.id,
                text: raw.text,
                add_newline: raw.add_newline,
            }
        }
        "terminalShow" => {
            let raw: RawTerminalShow = serde_json::from_value(value)
                .map_err(|e| format!("bad terminalShow event: {e}"))?;
            ExtHostEvent::TerminalShow {
                id: raw.id,
                preserve_focus: raw.preserve_focus,
            }
        }
        "terminalHide" => {
            let raw: RawTerminalId =
                serde_json::from_value(value).map_err(|e| format!("bad terminalHide event: {e}"))?;
            ExtHostEvent::TerminalHide { id: raw.id }
        }
        "terminalDispose" => {
            let raw: RawTerminalId = serde_json::from_value(value)
                .map_err(|e| format!("bad terminalDispose event: {e}"))?;
            ExtHostEvent::TerminalDispose { id: raw.id }
        }
        "terminalPtyWrite" => {
            let raw: RawTerminalPtyWrite = serde_json::from_value(value)
                .map_err(|e| format!("bad terminalPtyWrite event: {e}"))?;
            ExtHostEvent::TerminalPtyWrite {
                id: raw.id,
                data: raw.data,
            }
        }
        "terminalPtyExit" => {
            let raw: RawTerminalPtyExit = serde_json::from_value(value)
                .map_err(|e| format!("bad terminalPtyExit event: {e}"))?;
            ExtHostEvent::TerminalPtyExit {
                id: raw.id,
                code: raw.code,
            }
        }
        "startDebugging" => {
            let raw: RawDebugStart = serde_json::from_value(value)
                .map_err(|e| format!("bad startDebugging event: {e}"))?;
            ExtHostEvent::DebugStart {
                request_id: raw.request_id,
                name: raw.name,
                configuration: raw.configuration,
                folder: raw.folder,
            }
        }
        "stopDebugging" => {
            let raw: RawDebugStop = serde_json::from_value(value)
                .map_err(|e| format!("bad stopDebugging event: {e}"))?;
            ExtHostEvent::DebugStop {
                request_id: raw.request_id,
                session_id: raw.session_id,
            }
        }
        "addBreakpoints" => {
            let raw: RawDebugBreakpoints = serde_json::from_value(value)
                .map_err(|e| format!("bad addBreakpoints event: {e}"))?;
            ExtHostEvent::DebugAddBreakpoints {
                request_id: raw.request_id,
                breakpoints: raw.breakpoints,
            }
        }
        "removeBreakpoints" => {
            let raw: RawDebugBreakpoints = serde_json::from_value(value)
                .map_err(|e| format!("bad removeBreakpoints event: {e}"))?;
            ExtHostEvent::DebugRemoveBreakpoints {
                request_id: raw.request_id,
                breakpoints: raw.breakpoints,
            }
        }
        "debugConsoleAppend" => {
            let raw: RawDebugConsoleAppend = serde_json::from_value(value)
                .map_err(|e| format!("bad debugConsoleAppend event: {e}"))?;
            ExtHostEvent::DebugConsoleAppend {
                session_id: raw.session_id,
                text: raw.text,
                newline: raw.newline,
            }
        }
        "debugProvideConfigurationsResult" => {
            let raw: RawDebugProvideConfigurationsResult = serde_json::from_value(value)
                .map_err(|e| format!("bad debugProvideConfigurationsResult event: {e}"))?;
            ExtHostEvent::DebugProvideConfigurationsResult {
                request_id: raw.request_id,
                configurations: raw.configurations,
                error: raw.error,
            }
        }
        "debugResolveConfigurationResult" => {
            let raw: RawDebugResolveConfigurationResult = serde_json::from_value(value)
                .map_err(|e| format!("bad debugResolveConfigurationResult event: {e}"))?;
            ExtHostEvent::DebugResolveConfigurationResult {
                request_id: raw.request_id,
                configuration: raw.configuration,
                error: raw.error,
            }
        }
        "debugAdapterDescriptorResult" => {
            let raw: RawDebugAdapterDescriptorResult = serde_json::from_value(value)
                .map_err(|e| format!("bad debugAdapterDescriptorResult event: {e}"))?;
            ExtHostEvent::DebugAdapterDescriptorResult {
                request_id: raw.request_id,
                descriptor: raw.descriptor,
                error: raw.error,
            }
        }
        "treeProvider" => {
            let raw: RawViewEvent =
                serde_json::from_value(value).map_err(|e| format!("bad treeProvider event: {e}"))?;
            ExtHostEvent::TreeProvider {
                view_id: raw.view_id,
            }
        }
        "treeRefresh" => {
            let raw: RawViewEvent =
                serde_json::from_value(value).map_err(|e| format!("bad treeRefresh event: {e}"))?;
            ExtHostEvent::TreeRefresh {
                view_id: raw.view_id,
            }
        }
        "treeChildren" => {
            let raw: RawTreeChildren =
                serde_json::from_value(value).map_err(|e| format!("bad treeChildren event: {e}"))?;
            ExtHostEvent::TreeChildren {
                request_id: raw.request_id,
                view_id: raw.view_id,
                parent: raw.parent,
                items: raw.items,
                error: raw.error,
            }
        }
        "treeError" => {
            let raw: RawTreeError =
                serde_json::from_value(value).map_err(|e| format!("bad treeError event: {e}"))?;
            ExtHostEvent::TreeChildren {
                request_id: raw.request_id,
                view_id: raw.view_id,
                parent: None,
                items: Vec::new(),
                error: Some(raw.error),
            }
        }
        "webviewCreated" => {
            let raw: RawWebviewCreated = serde_json::from_value(value)
                .map_err(|e| format!("bad webviewCreated event: {e}"))?;
            ExtHostEvent::WebviewCreated {
                panel_id: raw.panel_id,
                view_type: raw.view_type,
                title: raw.title,
            }
        }
        "webviewUpdate" => {
            let raw: RawWebviewUpdate = serde_json::from_value(value)
                .map_err(|e| format!("bad webviewUpdate event: {e}"))?;
            ExtHostEvent::WebviewUpdate {
                panel_id: raw.panel_id,
                html: raw.html,
            }
        }
        "webviewPostMessage" => {
            let raw: RawWebviewPostMessage = serde_json::from_value(value)
                .map_err(|e| format!("bad webviewPostMessage event: {e}"))?;
            ExtHostEvent::WebviewPostMessage {
                panel_id: raw.panel_id,
                message: raw.message,
            }
        }
        "webviewReveal" => {
            let raw: RawWebviewPanel = serde_json::from_value(value)
                .map_err(|e| format!("bad webviewReveal event: {e}"))?;
            ExtHostEvent::WebviewReveal {
                panel_id: raw.panel_id,
            }
        }
        "webviewDispose" => {
            let raw: RawWebviewPanel = serde_json::from_value(value)
                .map_err(|e| format!("bad webviewDispose event: {e}"))?;
            ExtHostEvent::WebviewDispose {
                panel_id: raw.panel_id,
            }
        }
        "webviewViewUpdate" => {
            let raw: RawWebviewViewUpdate = serde_json::from_value(value)
                .map_err(|e| format!("bad webviewViewUpdate event: {e}"))?;
            ExtHostEvent::WebviewViewUpdate {
                view_id: raw.view_id,
                html: raw.html,
            }
        }
        "webviewViewPostMessage" => {
            let raw: RawWebviewViewPostMessage = serde_json::from_value(value)
                .map_err(|e| format!("bad webviewViewPostMessage event: {e}"))?;
            ExtHostEvent::WebviewViewPostMessage {
                view_id: raw.view_id,
                message: raw.message,
            }
        }
        "webviewViewShow" => {
            let raw: RawWebviewViewEvent = serde_json::from_value(value)
                .map_err(|e| format!("bad webviewViewShow event: {e}"))?;
            ExtHostEvent::WebviewViewShow {
                view_id: raw.view_id,
            }
        }
        "focusView" => {
            let raw: RawFocusView = serde_json::from_value(value)
                .map_err(|e| format!("bad focusView event: {e}"))?;
            ExtHostEvent::FocusView {
                view_id: raw.view_id,
                preserve_focus: raw.preserve_focus,
            }
        }
        "focusViewContainer" => {
            let raw: RawFocusViewContainer = serde_json::from_value(value)
                .map_err(|e| format!("bad focusViewContainer event: {e}"))?;
            ExtHostEvent::FocusViewContainer {
                container_id: raw.container_id,
                preserve_focus: raw.preserve_focus,
            }
        }
        "contextKey" => {
            let raw: RawContextKey = serde_json::from_value(value)
                .map_err(|e| format!("bad contextKey event: {e}"))?;
            ExtHostEvent::ContextKey {
                key: raw.key,
                value: raw.value,
            }
        }
        "languageConfiguration" => {
            let raw: RawLanguageConfiguration = serde_json::from_value(value)
                .map_err(|e| format!("bad languageConfiguration event: {e}"))?;
            ExtHostEvent::LanguageConfiguration {
                language_id: raw.language_id,
                configuration: raw.configuration,
            }
        }
        "languageResponse" => {
            let raw: RawLanguageResponse = serde_json::from_value(value)
                .map_err(|e| format!("bad languageResponse event: {e}"))?;
            ExtHostEvent::LanguageResponse {
                request_id: raw.request_id,
                kind: raw.kind,
                matched: raw.matched,
                ok: raw.ok,
                result: raw.result,
                error: raw.error,
            }
        }
        "chatOpen" => {
            let raw: RawChatOpen = serde_json::from_value(value)
                .map_err(|e| format!("bad chatOpen event: {e}"))?;
            ExtHostEvent::ChatOpen {
                query: raw.query,
                is_partial_query: raw.is_partial_query,
                preserve_input: raw.preserve_input,
                mode: raw.mode,
                previous_requests: raw.previous_requests,
            }
        }
        "inlineChatStart" => {
            let raw: RawInlineChatStart = serde_json::from_value(value)
                .map_err(|e| format!("bad inlineChatStart event: {e}"))?;
            ExtHostEvent::InlineChatStart {
                message: raw.message,
                auto_send: raw.auto_send,
                initial_range: raw.initial_range,
                initial_selection: raw.initial_selection,
                position: raw.position,
                attachments: raw.attachments,
            }
        }
        "chatPart" => {
            let edit_kind = value
                .get("part")
                .and_then(|part| part.get("kind"))
                .and_then(Value::as_str)
                .is_some_and(|kind| matches!(kind, "textEdit" | "workspaceEdit"));
            let raw: RawChatPart = match serde_json::from_value(value) {
                Ok(raw) => raw,
                // Malformed edit parts are dropped whole rather than turning
                // into a log event and losing the rest of the chat response.
                Err(_err) if edit_kind => return Ok(None),
                Err(e) => return Err(format!("bad chatPart event: {e}")),
            };
            if !chat_part_within_bounds(&raw.part) {
                return Ok(None);
            }
            ExtHostEvent::ChatPart {
                request_id: raw.request_id,
                part: raw.part,
            }
        }
        "chatFollowups" => {
            let raw: RawChatFollowups = serde_json::from_value(value)
                .map_err(|e| format!("bad chatFollowups event: {e}"))?;
            ExtHostEvent::ChatFollowups {
                request_id: raw.request_id,
                items: raw.items,
            }
        }
        "chatDone" => {
            let raw: RawChatDone = serde_json::from_value(value)
                .map_err(|e| format!("bad chatDone event: {e}"))?;
            ExtHostEvent::ChatDone {
                request_id: raw.request_id,
                ok: raw.ok,
                error: raw.error,
                cancelled: raw.cancelled,
                metadata: raw.metadata,
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_generation_is_monotonic() {
        let a = ExtensionHost::next_generation();
        let b = ExtensionHost::next_generation();
        let c = ExtensionHost::next_generation();
        assert!(a < b, "generation {} should be < {}", a, b);
        assert!(b < c, "generation {} should be < {}", b, c);
    }

    #[test]
    fn scripts_hash_is_deterministic_and_consistent() {
        // Same invocation yields same hash.
        let h1 = scripts_hash();
        let h2 = scripts_hash();
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 16, "hash must be 16 hex chars");
        // Hash is non-zero (extremely unlikely to collide with the seed).
        assert_ne!(h1, "0000000000000000", "hash must not be all zeros");
        // All hex characters.
        assert!(h1.chars().all(|c| c.is_ascii_hexdigit()), "hash must be hex");
    }

    #[test]
    fn log_preview_truncates_long_lines_on_char_boundaries() {
        let short = "small error";
        assert_eq!(log_preview(short), short);
        let long = "é".repeat(MAX_INVALID_EVENT_PREVIEW_BYTES);
        let preview = log_preview(&long);
        assert!(preview.len() <= MAX_INVALID_EVENT_PREVIEW_BYTES + '…'.len_utf8());
        assert!(preview.ends_with('…'));
        assert!(preview.starts_with('é'));
    }

    #[test]
    fn parse_event_unknown_type_returns_none() {
        let result = parse_event(json!({ "type": "nonexistent_event_type_xyz" })).unwrap();
        assert!(result.is_none(), "unknown type should return Ok(None)");

        // Object without type field.
        let no_type = parse_event(json!({ "key": "value" })).unwrap();
        assert!(no_type.is_none(), "missing type should return Ok(None)");

        // Non-string type.
        let bad_type = parse_event(json!({ "type": 42 })).unwrap();
        assert!(bad_type.is_none(), "non-string type should return Ok(None)");
    }

    #[test]
    fn parse_event_malformed_payload_returns_error() {
        // Type mismatch on a string field must be rejected, not silently
        // defaulted: #[serde(default)] only applies when the field is absent.
        let err = parse_event(json!({ "type": "log", "message": 123 })).unwrap_err();
        assert!(err.contains("bad log event"), "unexpected error: {err}");

        // Invalid enum/target value must also be rejected.
        let err = parse_event(json!({
            "type": "settingUpdate",
            "requestId": 1,
            "target": "workspace",
        }))
        .unwrap_err();
        assert!(
            err.contains("bad settingUpdate event"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn parse_setting_update_with_and_without_target() {
        // SettingUpdate with target = Global (1)
        let event = parse_event(json!({
            "type": "settingUpdate",
            "requestId": 10,
            "key": "editor.fontSize",
            "value": 14,
            "target": 1,
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::SettingUpdate {
                request_id,
                key,
                value,
                target,
            } => {
                assert_eq!(request_id, 10);
                assert_eq!(key, "editor.fontSize");
                assert_eq!(value, json!(14));
                assert_eq!(target, Some(1)); // Global
            }
            other => panic!("expected SettingUpdate, got {other:?}"),
        }

        // SettingUpdate with target = Workspace (2) — default when undefined.
        let event = parse_event(json!({
            "type": "settingUpdate",
            "requestId": 11,
            "key": "editor.tabSize",
            "value": 4,
            "target": 2,
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::SettingUpdate { target, .. } => {
                assert_eq!(target, Some(2)); // Workspace
            }
            other => panic!("expected SettingUpdate, got {other:?}"),
        }

        // SettingUpdate with target = WorkspaceFolder (3)
        let event = parse_event(json!({
            "type": "settingUpdate",
            "requestId": 12,
            "key": "files.encoding",
            "value": "utf-8",
            "target": 3,
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::SettingUpdate { target, .. } => {
                assert_eq!(target, Some(3)); // WorkspaceFolder
            }
            other => panic!("expected SettingUpdate, got {other:?}"),
        }

        // SettingUpdate without target (JS side omits when undefined).
        let event = parse_event(json!({
            "type": "settingUpdate",
            "requestId": 13,
            "key": "editor.minimap.enabled",
            "value": false,
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::SettingUpdate { target, .. } => {
                assert_eq!(target, None);
            }
            other => panic!("expected SettingUpdate, got {other:?}"),
        }
    }

    #[test]
    fn parse_setting_update_rejects_out_of_range_target() {
        for target in [0u8, 4, 255] {
            let err = parse_event(json!({
                "type": "settingUpdate",
                "requestId": 14,
                "key": "editor.fontSize",
                "value": 14,
                "target": target,
            }))
            .unwrap_err();
            assert!(
                err.contains("bad settingUpdate event"),
                "unexpected error for target {target}: {err}"
            );
        }
        // Out-of-range numeric values that do not fit u8 are also rejected.
        for target in [json!(256), json!(-1), json!(1.5)] {
            let err = parse_event(json!({
                "type": "settingUpdate",
                "key": "editor.fontSize",
                "value": 14,
                "target": target,
            }))
            .unwrap_err();
            assert!(
                err.contains("bad settingUpdate event"),
                "unexpected error for target {target}: {err}"
            );
        }
    }

    #[test]
    fn read_bounded_line_handles_crlf_invalid_utf8_truncation_and_eof() {
        let input = b"first\r\nsecond\n\xff\xfeok\nthis line is definitely too long\nnext\nlast";
        let mut reader = BufReader::new(&input[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 16).unwrap(),
            Some(("first".to_string(), false))
        );
        assert_eq!(
            read_bounded_line(&mut reader, 16).unwrap(),
            Some(("second".to_string(), false))
        );
        assert_eq!(
            read_bounded_line(&mut reader, 16).unwrap(),
            Some(("\u{fffd}\u{fffd}ok".to_string(), false))
        );
        // Oversized lines are drained through the next newline and truncated.
        assert_eq!(
            read_bounded_line(&mut reader, 8).unwrap(),
            Some(("this lin".to_string(), true))
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).unwrap(),
            Some(("next".to_string(), false))
        );
        // Final line without a trailing newline.
        assert_eq!(
            read_bounded_line(&mut reader, 8).unwrap(),
            Some(("last".to_string(), false))
        );
        assert_eq!(read_bounded_line(&mut reader, 8).unwrap(), None);

        // Oversized final line without a newline at EOF.
        let mut reader = BufReader::new(&b"abcdefgh"[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 3).unwrap(),
            Some(("abc".to_string(), true))
        );
        assert_eq!(read_bounded_line(&mut reader, 3).unwrap(), None);
    }

    #[test]
    fn parse_tree_error_and_tree_children() {
        // treeError: mapped to TreeChildren variant with error field.
        let event = parse_event(json!({
            "type": "treeError",
            "requestId": 42,
            "viewId": "myView",
            "error": "provider crashed",
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::TreeChildren {
                request_id,
                view_id,
                parent,
                items,
                error,
            } => {
                assert_eq!(request_id, 42);
                assert_eq!(view_id, "myView");
                assert_eq!(parent, None);
                assert!(items.is_empty());
                assert_eq!(error, Some("provider crashed".to_string()));
            }
            other => panic!("expected TreeChildren (via treeError), got {other:?}"),
        }

        // treeChildren with items.
        let event = parse_event(json!({
            "type": "treeChildren",
            "requestId": 43,
            "viewId": "myView",
            "parent": "root",
            "items": [
                {
                    "handle": "node1",
                    "label": "Node 1",
                    "collapsibleState": 1,
                }
            ],
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::TreeChildren {
                request_id,
                view_id,
                parent,
                ref items,
                error,
            } => {
                assert_eq!(request_id, 43);
                assert_eq!(view_id, "myView");
                assert_eq!(parent.as_deref(), Some("root"));
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].handle, "node1");
                assert_eq!(items[0].label, "Node 1");
                assert_eq!(items[0].collapsible_state, 1);
                assert_eq!(error, None);
            }
            other => panic!("expected TreeChildren, got {other:?}"),
        }
    }

    fn test_temp_base(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "bucode-exthost-test-{tag}-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[cfg(unix)]
    #[test]
    fn validate_private_dir_rejects_symlinks_non_dirs_and_other_owners() {
        use std::os::unix::fs::symlink;

        let base = test_temp_base("validate");
        let real = base.join("real");
        let link = base.join("link");
        let file = base.join("file");
        std::fs::create_dir_all(&real).unwrap();
        symlink(&real, &link).unwrap();
        std::fs::write(&file, b"x").unwrap();

        let uid = current_uid();
        let meta = std::fs::symlink_metadata(&link).unwrap();
        let err = validate_private_dir(&link, &meta, uid).unwrap_err();
        assert!(err.contains("symlink"), "unexpected error: {err}");

        let meta = std::fs::symlink_metadata(&file).unwrap();
        let err = validate_private_dir(&file, &meta, uid).unwrap_err();
        assert!(err.contains("not a directory"), "unexpected error: {err}");

        let meta = std::fs::symlink_metadata(&real).unwrap();
        let err = validate_private_dir(&real, &meta, uid.wrapping_add(1)).unwrap_err();
        assert!(err.contains("owned by uid"), "unexpected error: {err}");

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn ensure_private_dir_and_write_if_changed_roundtrip() {
        let base = test_temp_base("write");
        ensure_private_dir(&base).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&base)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }

        let file = base.join("host.js");
        write_if_changed(&file, "a").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Identical content is a no-op; changed content replaces the file.
        write_if_changed(&file, "a").unwrap();
        write_if_changed(&file, "b").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "b");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = base.join("link.js");
            symlink(&file, &link).unwrap();
            let err = write_if_changed(&link, "c").unwrap_err();
            assert!(err.contains("symlink"), "unexpected error: {err}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "b");
        }

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn extract_scripts_stages_private_vscode_shaped_app_root() {
        let cache = test_temp_base("app-root");
        let extracted = extract_scripts(Some(&cache)).unwrap();
        assert_eq!(
            extracted.entry.file_name().and_then(|name| name.to_str()),
            Some("bootstrap-fork.js")
        );
        let app_out = extracted.entry.parent().expect("bootstrap parent");
        assert_eq!(app_out.file_name().and_then(|name| name.to_str()), Some("out"));
        let app_root = app_out.parent().expect("app root");
        assert_eq!(app_root.file_name().and_then(|name| name.to_str()), Some("app"));

        assert_eq!(
            std::fs::read_to_string(&extracted.entry).unwrap(),
            APP_BOOTSTRAP_JS
        );
        assert_eq!(
            std::fs::read_to_string(app_root.join("product.json")).unwrap(),
            PRODUCT_JSON
        );
        assert_eq!(
            std::fs::read_to_string(app_out.join("package.json")).unwrap(),
            APP_OUT_PACKAGE_JSON
        );
        assert!(app_out.join("main.js").is_file());
        let desktop_workbench = app_out.join("vs").join("workbench");
        assert!(desktop_workbench.join("workbench.desktop.main.js").is_file());
        assert!(desktop_workbench.join("workbench.desktop.main.css").is_file());
        let workbench_html = app_out
            .join("vs")
            .join("code")
            .join("electron-browser")
            .join("workbench")
            .join("workbench.html");
        let html = std::fs::read_to_string(&workbench_html).unwrap();
        assert!(html.contains("</head>") && html.contains("</body>"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dirs = [
                app_root.to_path_buf(),
                app_out.to_path_buf(),
                app_out.join("vs"),
                desktop_workbench.clone(),
                app_out.join("vs").join("code"),
                app_out
                    .join("vs")
                    .join("code")
                    .join("electron-browser"),
                workbench_html.parent().unwrap().to_path_buf(),
            ];
            for dir in dirs {
                let mode = std::fs::symlink_metadata(&dir)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o700, "{} should be private", dir.display());
            }
            let files = [
                app_root.join("product.json"),
                app_out.join("package.json"),
                extracted.entry.clone(),
                app_out.join("main.js"),
                desktop_workbench.join("workbench.desktop.main.js"),
                desktop_workbench.join("workbench.desktop.main.css"),
                workbench_html.clone(),
            ];
            for file in files {
                let mode = std::fs::symlink_metadata(&file)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "{} should be private", file.display());
            }
        }

        // Repeated extraction is idempotent and returns the same entry path.
        let again = extract_scripts(Some(&cache)).unwrap();
        assert_eq!(again.entry, extracted.entry);
        std::fs::remove_dir_all(&cache).unwrap();
    }

    #[test]
    fn fnv1a64_is_deterministic() {
        let mut h = 0xcbf29ce484222325u64;
        super::fnv1a64(&mut h, b"test");
        let first = h;
        let mut h2 = 0xcbf29ce484222325u64;
        super::fnv1a64(&mut h2, b"test");
        assert_eq!(first, h2, "fnv1a64 must be deterministic");
        // Different input produces different hash.
        let mut h3 = 0xcbf29ce484222325u64;
        super::fnv1a64(&mut h3, b"test2");
        assert_ne!(first, h3, "different inputs must produce different hashes");
    }

    #[test]
    fn serializes_ext_host_messages_with_camel_case_fields() {
        let msg = ExtHostMessage::DidOpen {
            path: PathBuf::from("/tmp/a.txt"),
            language_id: "plaintext".into(),
            text: "abc".into(),
            version: 2,
        };
        let value = serde_json::to_value(&msg).unwrap();
        assert_eq!(value["type"], "didOpen");
        assert_eq!(value["path"], "/tmp/a.txt");
        assert_eq!(value["languageId"], "plaintext");
        assert_eq!(value["text"], "abc");
        assert_eq!(value["version"], 2);

        let active = serde_json::to_value(ExtHostMessage::SetActiveEditor {
            editor: Some(ActiveEditorSnapshot::new("/tmp/a.txt", "rust", "fn main() {}")),
        })
        .unwrap();
        assert_eq!(active["type"], "setActiveEditor");
        assert_eq!(active["editor"]["languageId"], "rust");
        assert_eq!(active["editor"]["text"], "fn main() {}");
        assert_eq!(active["editor"]["version"], 1);
    }

    #[test]
    fn serializes_chat_request_editor_context() {
        let context = ExtChatEditorContext {
            path: PathBuf::from("/tmp/inline.rs"),
            language_id: "rust".into(),
            text: "fn main() {}\n".into(),
            version: 7,
            selection: Some(ExtSelection::new(
                ExtPosition::new(1, 4),
                ExtPosition::new(2, 8),
            )),
            whole_range: Some(ExtRange {
                start: ExtPosition::new(0, 0),
                end: ExtPosition::new(2, 9),
            }),
        };

        // In-editor request carries location 4 and camelCase editor context.
        let editor = serde_json::to_value(ExtHostMessage::ChatRequest {
            id: 3,
            participant: "copilot".into(),
            command: Some("inline".into()),
            prompt: "fix it".into(),
            location: Some(4),
            editor_context: Some(context.clone()),
        })
        .unwrap();
        assert_eq!(editor["type"], "chatRequest");
        assert_eq!(editor["location"], 4);
        let ctx = &editor["editorContext"];
        assert_eq!(ctx["path"], "/tmp/inline.rs");
        assert_eq!(ctx["languageId"], "rust");
        assert_eq!(ctx["text"], "fn main() {}\n");
        assert_eq!(ctx["version"], 7);
        assert_eq!(ctx["selection"]["anchor"]["line"], 1);
        assert_eq!(ctx["selection"]["anchor"]["character"], 4);
        assert_eq!(ctx["selection"]["active"]["line"], 2);
        assert_eq!(ctx["selection"]["active"]["character"], 8);
        assert_eq!(ctx["wholeRange"]["start"]["line"], 0);
        assert_eq!(ctx["wholeRange"]["start"]["character"], 0);
        assert_eq!(ctx["wholeRange"]["end"]["line"], 2);
        assert_eq!(ctx["wholeRange"]["end"]["character"], 9);

        // Panel request keeps location and editorContext omitted for
        // byte-compatible panel messages.
        let panel = serde_json::to_value(ExtHostMessage::ChatRequest {
            id: 4,
            participant: "copilot".into(),
            command: None,
            prompt: "hello".into(),
            location: None,
            editor_context: None,
        })
        .unwrap();
        assert_eq!(panel["type"], "chatRequest");
        assert_eq!(panel["prompt"], "hello");
        assert!(panel.get("location").is_none());
        assert!(panel.get("editorContext").is_none());
        assert!(panel.get("command").is_none());

        // Context round-trips through serde_json.
        let encoded = serde_json::to_string(&context).unwrap();
        let decoded: ExtChatEditorContext = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, context);
        // Optional fields may be omitted when absent, and defaults apply.
        let minimal: ExtChatEditorContext =
            serde_json::from_str(r#"{"path":"/tmp/min.txt"}"#).unwrap();
        assert_eq!(minimal.language_id, "plaintext");
        assert_eq!(minimal.version, 1);
        assert_eq!(minimal.text, "");
        assert_eq!(minimal.selection, None);
        assert_eq!(minimal.whole_range, None);
    }

    #[test]
    fn parses_apply_edits_and_ready_events() {
        let event = parse_event(json!({
            "type": "applyEdits",
            "requestId": 7,
            "path": "/tmp/a.txt",
            "edits": [
                { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 }, "text": "X" }
            ]
        }))
        .unwrap()
        .unwrap();
        assert_eq!(
            event,
            ExtHostEvent::ApplyEdits {
                request_id: 7,
                path: PathBuf::from("/tmp/a.txt"),
                edits: vec![ExtEdit {
                    start: ExtPosition::new(0, 0),
                    end: ExtPosition::new(0, 0),
                    text: "X".into(),
                }],
            }
        );

        let ready = parse_event(json!({
            "type": "ready",
            "extensions": [{ "id": "demo", "name": "demo", "version": "1.0.0", "path": "/tmp/ext", "main": "index.js" }],
            "commands": [{ "command": "sample.hello", "title": "Hello", "extension": "demo" }]
        }))
        .unwrap()
        .unwrap();
        match ready {
            ExtHostEvent::Ready {
                extensions,
                commands,
            } => {
                assert_eq!(extensions.len(), 1);
                assert_eq!(extensions[0].id, "demo");
                assert_eq!(extensions[0].path, PathBuf::from("/tmp/ext"));
                assert!(!extensions[0].failed);
                assert_eq!(extensions[0].failed_reason, None);
                assert_eq!(commands[0].command, "sample.hello");
                assert_eq!(commands[0].title, "Hello");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parses_extension_failed_and_failed_ready_fields() {
        let ready = parse_event(json!({
            "type": "ready",
            "extensions": [{
                "id": "acme.bad",
                "enabled": true,
                "failed": true,
                "failedReason": "boom"
            }],
            "commands": []
        }))
        .unwrap()
        .unwrap();
        match ready {
            ExtHostEvent::Ready { extensions, .. } => {
                assert!(extensions[0].failed);
                assert_eq!(extensions[0].failed_reason.as_deref(), Some("boom"));
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let failed = parse_event(json!({
            "type": "extensionFailed",
            "id": "acme.bad",
            "error": "activation exploded"
        }))
        .unwrap()
        .unwrap();
        assert_eq!(
            failed,
            ExtHostEvent::ExtensionFailed {
                id: "acme.bad".into(),
                error: "activation exploded".into(),
            }
        );
    }

    #[test]
    fn serializes_debug_bridge_messages_and_parses_requests() {
        let msg = ExtHostMessage::DebugState {
            active_session: Some(ExtDebugSession {
                id: "debug-1".into(),
                debug_type: "mock".into(),
                name: "Mock Debug".into(),
                configuration: json!({ "name": "Mock Debug", "type": "mock" }),
                workspace_folder: Some(PathBuf::from("/tmp/ws")),
            }),
            breakpoints: vec![
                ExtDebugBreakpoint {
                    id: "/tmp/ws/main.rs:2".into(),
                    path: PathBuf::from("/tmp/ws/main.rs"),
                    line: 2,
                    column: None,
                    function_name: None,
                    enabled: true,
                    verified: false,
                    condition: Some("x".into()),
                    hit_condition: None,
                    log_message: None,
                },
                ExtDebugBreakpoint {
                    id: "function:main".into(),
                    path: PathBuf::new(),
                    line: 0,
                    column: None,
                    function_name: Some("main".into()),
                    enabled: true,
                    verified: true,
                    condition: None,
                    hit_condition: Some("2".into()),
                    log_message: None,
                },
            ],
        };
        let value = serde_json::to_value(&msg).unwrap();
        assert_eq!(value["type"], "debugState");
        assert_eq!(value["activeSession"]["id"], "debug-1");
        assert_eq!(value["activeSession"]["type"], "mock");
        assert_eq!(value["activeSession"]["workspaceFolder"], "/tmp/ws");
        assert_eq!(value["breakpoints"][0]["hitCondition"], serde_json::Value::Null);
        assert_eq!(value["breakpoints"][0]["enabled"], true);
        assert_eq!(value["breakpoints"][1]["functionName"], "main");
        assert_eq!(value["breakpoints"][1]["verified"], true);
        assert!(value["breakpoints"][1].get("path").is_none());

        let ack = serde_json::to_value(ExtHostMessage::AckDebug {
            id: 9,
            ok: false,
            error: Some("nope".into()),
            breakpoints: None,
        })
        .unwrap();
        assert_eq!(ack["type"], "ackDebug");
        assert_eq!(ack["id"], 9);
        assert_eq!(ack["ok"], false);
        assert_eq!(ack["error"], "nope");

        let start = parse_event(json!({
            "type": "startDebugging",
            "requestId": 4,
            "configuration": { "name": "Mock", "type": "mock", "request": "launch" }
        }))
        .unwrap()
        .unwrap();
        match start {
            ExtHostEvent::DebugStart {
                request_id,
                name,
                configuration,
                folder,
            } => {
                assert_eq!(request_id, 4);
                assert_eq!(name, None);
                assert_eq!(configuration.unwrap()["name"], "Mock");
                assert_eq!(folder, None);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let add = parse_event(json!({
            "type": "addBreakpoints",
            "requestId": 5,
            "breakpoints": [
                { "id": "a:1", "path": "/tmp/a.rs", "line": 1, "enabled": true, "verified": false },
                { "id": "a.rs:4:6", "path": "/tmp/a.rs", "line": 4, "column": 6, "enabled": true, "verified": false },
                { "id": "function:helper", "functionName": "helper", "enabled": true, "verified": false, "condition": "x > 1" }
            ]
        }))
        .unwrap()
        .unwrap();
        match add {
            ExtHostEvent::DebugAddBreakpoints {
                request_id,
                breakpoints,
            } => {
                assert_eq!(request_id, 5);
                assert_eq!(breakpoints.len(), 3);
                assert_eq!(breakpoints[0].id, "a:1");
                assert_eq!(breakpoints[0].path, PathBuf::from("/tmp/a.rs"));
                assert_eq!(breakpoints[0].function_name, None);
                assert!(breakpoints[0].enabled);
                assert_eq!(breakpoints[1].id, "a.rs:4:6");
                assert_eq!(breakpoints[1].column, Some(6));
                assert_eq!(breakpoints[2].id, "function:helper");
                assert!(breakpoints[2].path.as_os_str().is_empty());
                assert_eq!(breakpoints[2].function_name.as_deref(), Some("helper"));
                assert_eq!(breakpoints[2].condition.as_deref(), Some("x > 1"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parse_chat_events() {
        // chatOpen
        let event = parse_event(json!({
            "type": "chatOpen",
            "query": "Explain your comment.",
            "isPartialQuery": true,
            "preserveInput": false,
            "mode": "agent",
            "previousRequests": [
                { "request": "Review my code.", "response": "In file `a.rs` at line 3:  note" }
            ],
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::ChatOpen {
                query,
                is_partial_query,
                preserve_input,
                mode,
                previous_requests,
            } => {
                assert_eq!(query.as_deref(), Some("Explain your comment."));
                assert!(is_partial_query);
                assert!(!preserve_input);
                assert_eq!(mode.as_deref(), Some("agent"));
                assert_eq!(previous_requests.len(), 1);
                assert_eq!(previous_requests[0].request, "Review my code.");
                assert_eq!(
                    previous_requests[0].response,
                    "In file `a.rs` at line 3:  note"
                );
            }
            other => panic!("expected ChatOpen, got {other:?}"),
        }

        // inlineChatStart (full)
        let event = parse_event(json!({
            "type": "inlineChatStart",
            "message": "/fix broken",
            "autoSend": true,
            "initialRange": {
                "start": { "line": 1, "character": 2 },
                "end": { "line": 4, "character": 0 }
            },
            "initialSelection": {
                "anchor": { "line": 1, "character": 2 },
                "active": { "line": 3, "character": 7 }
            },
            "position": { "line": 2, "character": 5 },
            "attachments": ["/tmp/fixture.rs"],
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::InlineChatStart {
                message,
                auto_send,
                initial_range,
                initial_selection,
                position,
                attachments,
            } => {
                assert_eq!(message.as_deref(), Some("/fix broken"));
                assert!(auto_send);
                assert_eq!(
                    initial_range,
                    Some(ExtRange {
                        start: ExtPosition::new(1, 2),
                        end: ExtPosition::new(4, 0),
                    })
                );
                assert_eq!(
                    initial_selection,
                    Some(ExtSelection::new(
                        ExtPosition::new(1, 2),
                        ExtPosition::new(3, 7),
                    ))
                );
                assert_eq!(position, Some(ExtPosition::new(2, 5)));
                assert_eq!(attachments, vec!["/tmp/fixture.rs".to_string()]);
            }
            other => panic!("expected InlineChatStart, got {other:?}"),
        }

        // inlineChatStart (bare event opens the UI without options)
        let event = parse_event(json!({ "type": "inlineChatStart" }))
            .unwrap()
            .unwrap();
        match event {
            ExtHostEvent::InlineChatStart {
                message,
                auto_send,
                initial_range,
                initial_selection,
                position,
                attachments,
            } => {
                assert_eq!(message, None);
                assert!(!auto_send);
                assert_eq!(initial_range, None);
                assert_eq!(initial_selection, None);
                assert_eq!(position, None);
                assert!(attachments.is_empty());
            }
            other => panic!("expected InlineChatStart, got {other:?}"),
        }

        // chatPart
        let event = parse_event(json!({
            "type": "chatPart",
            "requestId": 100,
            "part": { "kind": "markdown", "text": "Hello" },
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::ChatPart {
                request_id,
                ref part,
            } => {
                assert_eq!(request_id, 100);
                assert_eq!(part.kind, "markdown");
                assert_eq!(part.text, "Hello");
            }
            other => panic!("expected ChatPart, got {other:?}"),
        }

        // chatFollowups
        let event = parse_event(json!({
            "type": "chatFollowups",
            "requestId": 101,
            "items": [{ "prompt": "Tell me more", "title": "More" }],
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::ChatFollowups {
                request_id,
                ref items,
            } => {
                assert_eq!(request_id, 101);
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].prompt, "Tell me more");
                assert_eq!(items[0].title, "More");
            }
            other => panic!("expected ChatFollowups, got {other:?}"),
        }

        // chatDone
        let event = parse_event(json!({
            "type": "chatDone",
            "requestId": 102,
            "ok": true,
            "cancelled": false,
            "metadata": { "model": "gpt-4" },
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::ChatDone {
                request_id,
                ok,
                cancelled,
                ref metadata,
                ..
            } => {
                assert_eq!(request_id, 102);
                assert!(ok);
                assert!(!cancelled);
                assert_eq!(metadata["model"], "gpt-4");
            }
            other => panic!("expected ChatDone, got {other:?}"),
        }
    }

    #[test]
    fn parse_chat_edit_parts() {
        // textEdit part with uri, edits, and isDone.
        let event = parse_event(json!({
            "type": "chatPart",
            "requestId": 42,
            "part": {
                "kind": "textEdit",
                "uri": "file:///workspace/src/lib.rs",
                "isDone": true,
                "edits": [{
                    "path": "/workspace/src/lib.rs",
                    "start": { "line": 10, "character": 4 },
                    "end": { "line": 10, "character": 12 },
                    "text": "new_name",
                }],
            },
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::ChatPart { request_id, part } => {
                assert_eq!(request_id, 42);
                assert_eq!(part.kind, "textEdit");
                assert_eq!(part.uri.as_deref(), Some("file:///workspace/src/lib.rs"));
                assert!(part.is_done);
                assert_eq!(part.edits.len(), 1);
                assert_eq!(
                    part.edits[0],
                    ExtWorkspaceTextEdit {
                        path: PathBuf::from("/workspace/src/lib.rs"),
                        start: ExtPosition::new(10, 4),
                        end: ExtPosition::new(10, 12),
                        text: "new_name".to_string(),
                    }
                );
                assert!(part.file_operations.is_empty());
            }
            other => panic!("expected ChatPart, got {other:?}"),
        }

        // workspaceEdit part with text edits and create/rename file operations.
        let event = parse_event(json!({
            "type": "chatPart",
            "requestId": 43,
            "part": {
                "kind": "workspaceEdit",
                "edits": [{
                    "path": "/workspace/src/a.ts",
                    "start": { "line": 2, "character": 0 },
                    "end": { "line": 2, "character": 5 },
                    "text": "let x = 1;",
                }],
                "fileOperations": [
                    {
                        "kind": "create",
                        "path": "/workspace/src/new.ts",
                        "overwrite": false,
                        "ignoreIfExists": false,
                    },
                    {
                        "kind": "delete",
                        "path": "/workspace/src/old.ts",
                        "recursive": true,
                        "ignoreIfNotExists": true,
                    },
                    {
                        "kind": "rename",
                        "oldPath": "/workspace/src/a.ts",
                        "newPath": "/workspace/src/b.ts",
                        "overwrite": true,
                        "ignoreIfExists": true,
                    },
                ],
            },
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::ChatPart { request_id, part } => {
                assert_eq!(request_id, 43);
                assert_eq!(part.kind, "workspaceEdit");
                assert!(!part.is_done);
                assert_eq!(part.uri, None);
                assert_eq!(part.edits.len(), 1);
                assert_eq!(part.edits[0].text, "let x = 1;");
                assert_eq!(
                    part.file_operations,
                    vec![
                        ExtFileOperation::Create {
                            path: PathBuf::from("/workspace/src/new.ts"),
                            overwrite: false,
                            ignore_if_exists: false,
                        },
                        ExtFileOperation::Delete {
                            path: PathBuf::from("/workspace/src/old.ts"),
                            recursive: true,
                            ignore_if_not_exists: true,
                        },
                        ExtFileOperation::Rename {
                            old_path: PathBuf::from("/workspace/src/a.ts"),
                            new_path: PathBuf::from("/workspace/src/b.ts"),
                            overwrite: true,
                            ignore_if_exists: true,
                        },
                    ]
                );
            }
            other => panic!("expected ChatPart, got {other:?}"),
        }

        // Old non-edit parts keep serde defaults for the edit fields.
        let event = parse_event(json!({
            "type": "chatPart",
            "requestId": 44,
            "part": { "kind": "markdown", "text": "Hello" },
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::ChatPart { part, .. } => {
                assert_eq!(part.kind, "markdown");
                assert!(!part.is_done);
                assert!(part.edits.is_empty());
                assert!(part.file_operations.is_empty());
            }
            other => panic!("expected ChatPart, got {other:?}"),
        }

        // An isDone marker without edits is accepted for the existing target.
        let event = parse_event(json!({
            "type": "chatPart",
            "requestId": 45,
            "part": {
                "kind": "textEdit",
                "uri": "file:///workspace/src/lib.rs",
                "isDone": true,
            },
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::ChatPart { part, .. } => {
                assert_eq!(part.kind, "textEdit");
                assert!(part.is_done);
                assert!(part.edits.is_empty());
                assert!(part.file_operations.is_empty());
            }
            other => panic!("expected ChatPart, got {other:?}"),
        }
    }

    #[test]
    fn chat_edit_parts_drop_oversized_and_invalid_payloads() {
        let edit = |line: u32| {
            json!({
                "path": "/workspace/src/lib.rs",
                "start": { "line": line, "character": 0 },
                "end": { "line": line, "character": 1 },
                "text": "x",
            })
        };
        let event_with_edits = |edits: Vec<Value>| {
            json!({
                "type": "chatPart",
                "requestId": 1,
                "part": {
                    "kind": "textEdit",
                    "uri": "file:///workspace/src/lib.rs",
                    "edits": edits,
                },
            })
        };

        // Exactly the limit is accepted; one more edit is dropped whole.
        let max_edits: Vec<Value> = (0..MAX_CHAT_PART_EDITS as u32).map(edit).collect();
        assert!(parse_event(event_with_edits(max_edits.clone()))
            .unwrap()
            .is_some());
        let mut too_many = max_edits;
        too_many.push(edit(100));
        assert!(parse_event(event_with_edits(too_many)).unwrap().is_none());

        // Total replacement text bytes over the cap are dropped, not truncated.
        let oversized_text = "x".repeat(MAX_CHAT_PART_EDIT_TEXT_BYTES + 1);
        let event = parse_event(json!({
            "type": "chatPart",
            "requestId": 1,
            "part": {
                "kind": "textEdit",
                "uri": "file:///workspace/src/lib.rs",
                "edits": [{
                    "path": "/workspace/src/lib.rs",
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 1 },
                    "text": oversized_text,
                }],
            },
        }))
        .unwrap();
        assert!(event.is_none());

        // Too many file operations are dropped.
        let file_ops: Vec<Value> = (0..=MAX_CHAT_PART_FILE_OPS)
            .map(|i| {
                json!({
                    "kind": "create",
                    "path": format!("/workspace/src/f{i}.ts"),
                    "overwrite": false,
                    "ignoreIfExists": false,
                })
            })
            .collect();
        let event = parse_event(json!({
            "type": "chatPart",
            "requestId": 1,
            "part": { "kind": "workspaceEdit", "edits": [], "fileOperations": file_ops },
        }))
        .unwrap();
        assert!(event.is_none());

        // Non-file URIs, relative paths, reversed ranges, negative positions,
        // and oversized paths/URIs drop the whole edit part.
        for part in [
            json!({
                "kind": "textEdit",
                "uri": "untitled:Untitled-1",
                "edits": [edit(0)],
            }),
            json!({
                "kind": "textEdit",
                "uri": "file:///workspace/src/lib.rs",
                "edits": [{
                    "path": "src/lib.rs",
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 1 },
                    "text": "x",
                }],
            }),
            json!({
                "kind": "textEdit",
                "uri": "file:///workspace/src/lib.rs",
                "edits": [{
                    "path": "/workspace/src/lib.rs",
                    "start": { "line": 2, "character": 0 },
                    "end": { "line": 1, "character": 0 },
                    "text": "x",
                }],
            }),
            json!({
                "kind": "textEdit",
                "uri": "file:///workspace/src/lib.rs",
                "edits": [{
                    "path": "/workspace/src/lib.rs",
                    "start": { "line": -1, "character": 0 },
                    "end": { "line": 0, "character": 0 },
                    "text": "x",
                }],
            }),
            json!({
                "kind": "textEdit",
                "uri": "http://example.com/a.rs",
                "edits": [edit(0)],
            }),
            json!({
                "kind": "workspaceEdit",
                "edits": [{
                    "path": format!("/workspace/{}", "a".repeat(MAX_CHAT_PART_PATH_BYTES)),
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": 0, "character": 1 },
                    "text": "x",
                }],
            }),
            json!({
                "kind": "textEdit",
                "uri": format!("file:///workspace/{}", "a".repeat(MAX_CHAT_PART_EDIT_URI_BYTES)),
                "edits": [edit(0)],
            }),
        ] {
            let event = parse_event(json!({
                "type": "chatPart",
                "requestId": 1,
                "part": part,
            }))
            .unwrap();
            assert!(event.is_none(), "invalid edit part should be dropped: {part}");
        }

        // Malformed edit entries are dropped whole too.
        for part in [
            json!({
                "kind": "textEdit",
                "uri": "file:///workspace/src/lib.rs",
                "edits": [42],
            }),
            json!({
                "kind": "textEdit",
                "uri": "file:///workspace/src/lib.rs",
                "edits": [{
                    "path": "/workspace/src/lib.rs",
                    "start": { "line": 5, "character": 0 },
                    "text": "missing end defaults to 0,0 and reverses the range",
                }],
            }),
            json!({
                "kind": "workspaceEdit",
                "edits": [],
                "fileOperations": [{ "kind": "create", "path": "relative.ts" }],
            }),
            json!({
                "kind": "markdown",
                "text": "not an edit part",
                "edits": [edit(0)],
            }),
        ] {
            let event = parse_event(json!({
                "type": "chatPart",
                "requestId": 1,
                "part": part,
            }))
            .unwrap();
            assert!(event.is_none(), "malformed edit part should be dropped: {part}");
        }
    }

    #[test]
    fn parse_output_and_output_show_events() {
        // output event
        let event = parse_event(json!({
            "type": "output",
            "channel": "My Extension",
            "text": "hello\n",
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::Output { channel, text } => {
                assert_eq!(channel, "My Extension");
                assert_eq!(text, "hello\n");
            }
            other => panic!("expected Output, got {other:?}"),
        }

        // outputShow event
        let event = parse_event(json!({
            "type": "outputShow",
            "channel": "My Extension",
            "preserveFocus": true,
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::OutputShow {
                channel,
                preserve_focus,
            } => {
                assert_eq!(channel, "My Extension");
                assert!(preserve_focus);
            }
            other => panic!("expected OutputShow, got {other:?}"),
        }
    }

    #[test]
    fn parse_diagnostics_context_key_and_status_bar_events() {
        // diagnostics
        let event = parse_event(json!({
            "type": "diagnostics",
            "path": "/tmp/a.rs",
            "diagnostics": [
                { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 5 }, "message": "oops", "severity": 0 }
            ],
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::Diagnostics { path, ref diagnostics } => {
                assert_eq!(path, PathBuf::from("/tmp/a.rs"));
                assert_eq!(diagnostics.len(), 1);
                assert_eq!(diagnostics[0].message, "oops");
                assert_eq!(diagnostics[0].severity, 0);
            }
            other => panic!("expected Diagnostics, got {other:?}"),
        }

        // contextKey
        let event = parse_event(json!({
            "type": "contextKey",
            "key": "myContext",
            "value": true,
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::ContextKey { key, value } => {
                assert_eq!(key, "myContext");
                assert_eq!(value, json!(true));
            }
            other => panic!("expected ContextKey, got {other:?}"),
        }

        // statusBar (minimal payload: safe defaults)
        let event = parse_event(json!({
            "type": "statusBar",
            "id": "myStatus",
            "text": "hello",
            "visible": true,
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::StatusBar {
                id,
                text,
                visible,
                alignment,
                priority,
                color,
                background_color,
                name,
                accessibility_information,
                ..
            } => {
                assert_eq!(id, "myStatus");
                assert_eq!(text, "hello");
                assert!(visible);
                assert_eq!(alignment, 1);
                assert_eq!(priority, 0);
                assert_eq!(color, None);
                assert_eq!(background_color, None);
                assert_eq!(name, "");
                assert_eq!(accessibility_information, None);
            }
            other => panic!("expected StatusBar, got {other:?}"),
        }

        // statusBar (full payload including accessibility metadata)
        let event = parse_event(json!({
            "type": "statusBar",
            "id": "myStatus",
            "text": "hello",
            "tooltip": "tip",
            "command": "cmd",
            "visible": true,
            "alignment": 2,
            "priority": 100,
            "color": "statusBarItem.errorForeground",
            "backgroundColor": "#112233",
            "name": "My Status",
            "accessibilityInformation": { "label": "Status", "role": "button" }
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::StatusBar {
                id,
                tooltip,
                command,
                alignment,
                priority,
                color,
                background_color,
                name,
                accessibility_information,
                ..
            } => {
                assert_eq!(id, "myStatus");
                assert_eq!(tooltip.as_deref(), Some("tip"));
                assert_eq!(command.as_deref(), Some("cmd"));
                assert_eq!(alignment, 2);
                assert_eq!(priority, 100);
                assert_eq!(color.as_deref(), Some("statusBarItem.errorForeground"));
                assert_eq!(background_color.as_deref(), Some("#112233"));
                assert_eq!(name, "My Status");
                let accessibility = accessibility_information.expect("accessibility info");
                assert_eq!(accessibility.label, "Status");
                assert_eq!(accessibility.role.as_deref(), Some("button"));
            }
            other => panic!("expected StatusBar, got {other:?}"),
        }
    }

    #[test]
    fn serializes_ack_setting_update_message() {
        let msg = ExtHostMessage::AckSettingUpdate {
            id: 10,
            ok: true,
            error: None,
        };
        let value = serde_json::to_value(&msg).unwrap();
        assert_eq!(value["type"], "ackSettingUpdate");
        assert_eq!(value["id"], 10);
        assert_eq!(value["ok"], true);
        assert!(value.get("error").is_none());

        let msg = ExtHostMessage::AckSettingUpdate {
            id: 11,
            ok: false,
            error: Some("permission denied".into()),
        };
        let value = serde_json::to_value(&msg).unwrap();
        assert_eq!(value["type"], "ackSettingUpdate");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"], "permission denied");
    }

    #[test]
    fn serializes_language_request_message() {
        // LanguageRequest serializes with camelCase fields.
        let msg = ExtHostMessage::LanguageRequest {
            id: 5,
            kind: "completion".into(),
            path: PathBuf::from("/tmp/a.rs"),
            language_id: "rust".into(),
            line: 10,
            character: 3,
            end_line: None,
            end_character: None,
            trigger_kind: Some(1),
            trigger_character: Some(".".into()),
            new_name: None,
            context: json!({}),
        };
        let value = serde_json::to_value(&msg).unwrap();
        assert_eq!(value["type"], "languageRequest");
        assert_eq!(value["id"], 5);
        assert_eq!(value["kind"], "completion");
        assert_eq!(value["path"], "/tmp/a.rs");
        assert_eq!(value["languageId"], "rust");
        assert_eq!(value["line"], 10);
        assert_eq!(value["character"], 3);
        assert_eq!(value["triggerKind"], 1);
        assert_eq!(value["triggerCharacter"], ".");
        // endLine and endCharacter should be absent (None).
        assert!(value.get("endLine").is_none());
        assert!(value.get("endCharacter").is_none());
        assert!(value.get("newName").is_none());
    }

    #[test]
    fn scripts_hash_is_stable() {
        assert_eq!(scripts_hash(), scripts_hash());
        assert_eq!(scripts_hash().len(), 16);
    }

    #[test]
    fn parses_workspace_edit_rename_ignore_if_exists() {
        let event = parse_event(json!({
            "type": "applyWorkspaceEdit",
            "requestId": 4,
            "edits": [],
            "fileOperations": [{
                "kind": "rename",
                "oldPath": "/tmp/old.txt",
                "newPath": "/tmp/new.txt",
                "overwrite": false,
                "ignoreIfExists": true
            }]
        }))
        .unwrap()
        .unwrap();
        match event {
            ExtHostEvent::ApplyWorkspaceEdit { file_operations, .. } => {
                assert_eq!(
                    file_operations,
                    vec![ExtFileOperation::Rename {
                        old_path: PathBuf::from("/tmp/old.txt"),
                        new_path: PathBuf::from("/tmp/new.txt"),
                        overwrite: false,
                        ignore_if_exists: true,
                    }]
                );
            }
            other => panic!("expected ApplyWorkspaceEdit, got {other:?}"),
        }
    }
}
