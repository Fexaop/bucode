//! Workbench side of the Bun extension host: lifecycle, document/active-editor
//! sync, command palette contributions, status bar items, applying extension
//! edits, and the Extensions sidebar view.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use blenderui::prelude::*;

use crate::model::debug::normalize_debug_path;
use crate::model::document::{Position, TextDocument, char_col_from_utf16, utf16_col};
use crate::model::launch::parse_configuration_value;
use crate::model::syntax::{GrammarSpec, Language, LanguageSpec};
use crate::services::exthost::{
    ActiveEditorSnapshot, CommandContribution, CustomEditorContribution, CustomEditorSelector,
    ExtDebugBreakpoint, ExtDebugSession, ExtEdit, ExtFileOperation, ExtHostEvent,
    ExtHostEventCallback, ExtHostMessage, ExtPosition, ExtRange, ExtSelection, ExtTextChange,
    ExtWorkspaceTextEdit, ExtensionHost, ExtensionHostOptions, ExtensionInfo, ExtTreeItem,
    MenuContribution, ViewContainerContribution, ViewContribution,
};
use crate::services::lsp::Diagnostic;
use crate::services::{marketplace, vsix};
use lsp_types::Uri as LspUri;
use serde_json::Value;

use super::icons;
use super::{
    ContextMenuTarget, ExtClipboardOp, ExtInputState, ExtLanguagePending, ExtNotification,
    ExtPickState, ExtProgressState, ExtQuickPickRequest, ExtToastNotification,
    ExtViewMenuState, FocusArea,
    InlineActivitySnapshot, InlineCompletionCommand, InlineCompletionItemState,
    InlineCompletionState, InputPurpose, InputState, Overlay, PaletteMode, PanelTab, SidebarView,
    Workbench,
};

/// Workbench-scoped key for extension-host lifecycle, retry/backoff,
/// diagnostics ownership and pending request bookkeeping.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ExtHostScope {
    config_dir: PathBuf,
    root: PathBuf,
}

#[derive(Clone, Debug)]
struct ExtTreeRequestExpectation {
    view_id: String,
    parent: Option<String>,
}

#[derive(Default)]
struct ExtHostScopeState {
    /// Generation id of the currently active/starting host. Zero means no
    /// live host owns this scope; events from older generations are ignored.
    generation: u64,
    /// Consecutive failed starts or unexpected exits since the last Ready.
    attempts: u32,
    next_retry: Option<Instant>,
    /// True once the candidate extension directories were scanned and found
    /// to contain no extension folders. Cleared when the host is reset.
    scanned_no_extensions: bool,
    /// Diagnostics last published by extension hosts for this scope, keyed by
    /// `Workbench::diag_key`. Used to clear only extension-owned diagnostics
    /// on exit/reset without discarding newer LSP diagnostics.
    diagnostics: HashMap<PathBuf, Vec<Diagnostic>>,
    /// Insertion timestamps for pending extension language/inline requests.
    pending_requests: HashMap<i64, Instant>,
    /// Outstanding tree-children requests (request id -> expected view/parent).
    tree_requests: HashMap<i64, ExtTreeRequestExpectation>,
}

static EXT_HOST_SCOPE_STATES: LazyLock<Mutex<HashMap<ExtHostScope, ExtHostScopeState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

const EXT_HOST_RETRY_BASE_MS: u64 = 500;
const EXT_HOST_RETRY_MAX_MS: u64 = 30_000;
const EXT_PENDING_TIMEOUT: Duration = Duration::from_secs(30);
const EXT_PENDING_LIMIT: usize = 512;
const EXT_NOTIFICATION_LIMIT: usize = 4;

fn ext_host_scope_states() -> std::sync::MutexGuard<'static, HashMap<ExtHostScope, ExtHostScopeState>> {
    EXT_HOST_SCOPE_STATES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Latest-query slot for the marketplace search worker. Rapid typing replaces
/// the pending query instead of spawning a sleeping thread per keystroke.
struct MarketplaceSearchJob {
    base: String,
    query: String,
    generation: u64,
}

struct MarketplaceSearchState {
    job: Option<MarketplaceSearchJob>,
    closed: bool,
}

pub(super) struct MarketplaceSearchScheduler {
    shared: Arc<(Mutex<MarketplaceSearchState>, std::sync::Condvar)>,
    thread: Option<thread::JoinHandle<()>>,
}

impl MarketplaceSearchScheduler {
    fn spawn(
        ui: UiSender,
        weak: WeakEntity<Workbench>,
    ) -> Result<Self, String> {
        let shared = Arc::new((
            Mutex::new(MarketplaceSearchState {
                job: None,
                closed: false,
            }),
            std::sync::Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("bucode-marketplace-search".into())
            .spawn(move || marketplace_search_worker(worker_shared, ui, weak))
            .map_err(|e| format!("cannot start marketplace search worker: {e}"))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    fn schedule(&self, job: MarketplaceSearchJob) -> bool {
        if self.thread.is_none() {
            return false;
        }
        let (lock, cv) = &*self.shared;
        let mut state = lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return false;
        }
        state.job = Some(job);
        cv.notify_one();
        true
    }

    pub(super) fn shutdown(&mut self) {
        let (lock, cv) = &*self.shared;
        {
            let mut state = lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closed = true;
            state.job = None;
        }
        cv.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for MarketplaceSearchScheduler {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn marketplace_search_worker(
    shared: Arc<(Mutex<MarketplaceSearchState>, std::sync::Condvar)>,
    ui: UiSender,
    weak: WeakEntity<Workbench>,
) {
    let (lock, cv) = &*shared;
    loop {
        let mut state = lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut job = loop {
            if state.closed {
                return;
            }
            if let Some(job) = state.job.take() {
                break job;
            }
            state = cv
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        };
        let mut deadline = Instant::now() + Duration::from_millis(90);
        loop {
            if state.closed {
                return;
            }
            if let Some(newer) = state.job.take() {
                job = newer;
                deadline = Instant::now() + Duration::from_millis(90);
            }
            let now = Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                break;
            };
            let (next, timeout) = cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
            if timeout.timed_out() || state.closed || state.job.is_some() {
                continue;
            }
        }
        drop(state);
        let result = marketplace::search(&job.base, &job.query);
        let generation = job.generation;
        let _ = ui.send(move |app| {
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
    }
}

fn ext_retry_delay(attempts: u32) -> Duration {
    let exponent = attempts.saturating_sub(1).min(20);
    let millis = EXT_HOST_RETRY_BASE_MS
        .saturating_mul(1u64 << exponent)
        .min(EXT_HOST_RETRY_MAX_MS);
    Duration::from_millis(millis)
}

/// Whether a `when` expression contains `key` as a standalone word token.
/// Quoted strings and regexes are intentionally not treated as key references.
fn when_mentions_key(when: &str, key: &str) -> bool {
    if when.is_empty() || key.is_empty() {
        return false;
    }
    let is_boundary = |ch: char| {
        ch.is_whitespace() || matches!(ch, '!' | '=' | '~' | '&' | '|' | '(' | ')' | '<' | '>')
    };
    when.match_indices(key).any(|(idx, _)| {
        let before = when[..idx].chars().next_back();
        let after = when[idx + key.len()..].chars().next();
        before.is_none_or(is_boundary) && after.is_none_or(is_boundary)
    })
}

/// Collapse duplicate extension records by case-insensitive id, keeping the
/// first (discovery already prefers the newest version).
fn dedupe_extensions_by_id(extensions: Vec<ExtensionInfo>) -> Vec<ExtensionInfo> {
    let mut seen = HashSet::with_capacity(extensions.len());
    let mut out = Vec::with_capacity(extensions.len());
    for ext in extensions {
        let id = ext.id.trim();
        let key = if id.is_empty() {
            format!("\0path:{}", ext.path.to_string_lossy().to_ascii_lowercase())
        } else {
            id.to_ascii_lowercase()
        };
        if seen.insert(key) {
            out.push(ext);
        }
    }
    out
}

/// Whether an extension can currently contribute executable commands and
/// menus. Disabled and failed extensions remain listed but unavailable.
fn extension_is_available(ext: &ExtensionInfo) -> bool {
    ext.enabled && !ext.failed
}

fn normalize_named_icon(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return None;
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains('(')
        || trimmed.contains(')')
    {
        // Keep the parentheses of a leading `$(name)` wrapper, but reject
        // stray ones or path-like values.
        if trimmed.starts_with("$(")
            && trimmed.ends_with(')')
            && !trimmed.contains('/')
            && !trimmed.contains('\\')
            && !trimmed.contains('\0')
        {
            let inner = &trimmed[2..trimmed.len() - 1];
            if !inner.is_empty() && !inner.contains('(') && !inner.contains(')') {
                return Some(trimmed.to_string());
            }
        }
        return None;
    }
    if trimmed.starts_with("$(") && !trimmed.ends_with(')') {
        return None;
    }
    let name = icons::icon_lookup_name(trimmed);
    if name.is_empty() || name.len() > 200 {
        return None;
    }
    Some(trimmed.to_string())
}

/// Validate a contributed container/view icon. Named icons win; paths must
/// stay inside the extension root and point to a regular file. Manifests
/// processed by older hosts sometimes resolved `$(name)` / `codicon-*` as
/// relative paths, so recover those names from bogus path basenames.
fn normalize_extension_icon(
    icon: Option<PathBuf>,
    icon_name: Option<&str>,
    extension_root: &Path,
) -> (Option<PathBuf>, Option<String>) {
    if let Some(name) = icon_name.and_then(normalize_named_icon) {
        return (None, Some(name));
    }
    let Some(path) = icon else {
        return (None, None);
    };
    if let Some(resolved) =
        crate::model::theme::resolve_theme_contribution_path(&path, extension_root)
    {
        if resolved.is_file() {
            return (Some(resolved), None);
        }
    }
    let basename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if let Some(name) = normalize_named_icon(basename) {
        let named = basename.starts_with("$(") || basename.starts_with("codicon-");
        if named || !basename.contains('.') {
            return (None, Some(name));
        }
    }
    (None, None)
}

/// Lexically normalize a path without touching the filesystem.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !path.is_absolute() {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve an existing path prefix through symlinks while retaining any
/// non-existing tail. Returns the canonical path. Dangling symlinks and
/// metadata errors are rejected instead of being treated as missing, so a
/// write cannot silently follow a symlink outside the workspace.
fn canonicalize_with_missing(path: &Path) -> Result<PathBuf, String> {
    let normalized = lexical_normalize(path);
    let mut existing = normalized.clone();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut found = false;
    loop {
        if existing.as_os_str().is_empty() {
            break;
        }
        match std::fs::symlink_metadata(&existing) {
            Ok(_) => {
                found = true;
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = existing.file_name().map(|name| name.to_os_string()) else {
                    break;
                };
                suffix.push(name);
                if !existing.pop() {
                    break;
                }
            }
            Err(err) => {
                return Err(format!("cannot inspect {}: {err}", existing.display()));
            }
        }
    }
    let mut out = if found {
        existing
            .canonicalize()
            .map_err(|e| format!("cannot resolve {}: {e}", existing.display()))?
    } else {
        existing
    };
    for part in suffix.into_iter().rev() {
        out.push(part);
    }
    Ok(out)
}

/// Validate an `env.openExternal` target before handing it to the OS opener.
/// Only http(s) and mailto URIs are accepted, and the URI is rejected if it
/// contains whitespace/control characters or an invalid authority/address.
///
/// Relies on fluent-uri (via lsp-types) for RFC 3986 parsing, then applies
/// bucode-specific policy checks (allowed schemes, host/port rules). This is
/// a cold event path — no per-keystroke allocations.
fn validate_external_uri(uri: &str) -> Result<String, String> {
    // Reject raw whitespace/control characters before any processing. The
    // check is on the original input so leading/trailing whitespace is never
    // accepted (unlike the old trim()-first approach).
    if uri.is_empty() {
        return Err("empty URI".to_string());
    }
    if uri
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\0')
    {
        return Err("URI contains whitespace or control characters".to_string());
    }

    // Parse with lsp_types::Uri (backed by fluent-uri), which strictly
    // implements RFC 3986 and already rejects leading/trailing whitespace,
    // bad scheme chars, malformed authority, etc.  This is a cold event
    // path; the owned URI string is a single allocation.
    let parsed: LspUri = uri
        .parse()
        .map_err(|e| format!("invalid URI: {e}"))?;

    let scheme = parsed
        .scheme()
        .ok_or_else(|| "URI is missing a scheme".to_string())?;

    #[allow(clippy::if_not_else)]
    if scheme.eq_lowercase("http") || scheme.eq_lowercase("https") {
        let auth = parsed
            .authority()
            .ok_or_else(|| "web URI requires // and a host".to_string())?;
        let host = auth.host();
        let host_str = host.as_str();

        // Empty host check (e.g. "http:///path")
        if host_str.is_empty() {
            return Err("URI host is empty".to_string());
        }

        // Validate port if present — reject empty, non-numeric, or out of
        // range as a bucode policy (fluent-uri accepts empty port).
        if let Some(port_str) = auth.port() {
            if port_str.is_empty()
                || !port_str.bytes().all(|b| b.is_ascii_digit())
            {
                return Err("URI has an invalid port".to_string());
            }
            let port_val: u32 = port_str
                .parse()
                .map_err(|_| "URI has an invalid port".to_string())?;
            if port_val == 0 || port_val > 65535 {
                return Err("URI has an invalid port".to_string());
            }
        }

        // bucode-specific host validation for registered names (DNS-like
        // labels). fluent-uri already validated RFC syntax; we enforce
        // additional policy rules as VS Code does. Bracketed IPv6 literals
        // and valid dotted-quad IPv4 addresses skip the label rules; all
        // other hosts (including ".", "..", leading/trailing dots) must be
        // valid DNS-style labels.
        let host_is_ipv6 = host_str.starts_with('[') && host_str.ends_with(']');
        let host_is_ipv4 = host_str.parse::<std::net::Ipv4Addr>().is_ok();
        if !host_is_ipv6 && !host_is_ipv4 {
            if host_str.chars().all(|ch| ch == '.') {
                return Err("URI host is empty".to_string());
            }
            if host_str.starts_with('.') || host_str.ends_with('.') || host_str.contains("..") {
                return Err("URI has an invalid host".to_string());
            }
            if !host_str.split('.').all(|label| {
                !label.is_empty()
                    && label
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-')
                        && !label.starts_with('-')
                        && !label.ends_with('-')
            }) {
                return Err("URI has an invalid host".to_string());
            }
        }

        Ok(uri.to_string())
    } else if scheme.eq_lowercase("mailto") {
        // fluent-uri parses mailto: addresses; extract the path (the
        // address part) and validate it.
        let path_str = parsed.path().as_str();
        if path_str.is_empty() {
            return Err("mailto URI is missing an address".to_string());
        }
        let address = path_str.split('?').next().unwrap_or("");
        if address.is_empty() {
            return Err("mailto URI is missing an address".to_string());
        }
        let (local, domain) = address
            .split_once('@')
            .ok_or_else(|| "mailto URI has an invalid address".to_string())?;
        if local.is_empty()
            || domain.is_empty()
            || domain.contains('@')
            || !local.chars().all(|ch| {
                ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '%' | '+' | '-' | '!')
            })
            || !domain
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
        {
            return Err("mailto URI has an invalid address".to_string());
        }
        Ok(uri.to_string())
    } else if scheme.eq_lowercase("file") {
        Err("file URIs are not allowed".to_string())
    } else {
        Err(format!("unsupported URI scheme: {}", scheme.as_str()))
    }
}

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

fn render_ext_skeleton_rows(rows: usize) -> Div {
    const TITLE_WIDTHS: [&str; 4] = ["ext-w-md", "ext-w-lg", "ext-w-sm", "ext-w-md"];
    const DESC_WIDTHS: [&str; 4] = ["ext-w-lg", "ext-w-md", "ext-w-lg", "ext-w-sm"];
    let mut list = div().class("ext-skeleton-list");
    for i in 0..rows {
        list = list.child(
            div()
                .class("ext-skeleton-row")
                .child(div().class("ext-skeleton-icon"))
                .child(
                    div()
                        .class("ext-skeleton-info")
                        .child(div().class(format!(
                            "ext-skeleton-line {}",
                            TITLE_WIDTHS[i % TITLE_WIDTHS.len()]
                        )))
                        .child(div().class(format!(
                            "ext-skeleton-line ext-skeleton-dim {}",
                            DESC_WIDTHS[i % DESC_WIDTHS.len()]
                        )))
                        .child(div().class("ext-skeleton-line ext-skeleton-faint ext-w-xs")),
                ),
        );
    }
    list
}

fn render_ext_loading_panel(id: &'static str, title: &str, subtitle: &str, rows: usize) -> Div {
    div()
        .id(id)
        .class("ext-loading-state")
        .child(
            div()
                .class("ext-loading-header")
                .child(
                    div()
                        .class("ext-loading-icon")
                        .child(icons::icon(icons::EXTENSIONS)),
                )
                .child(
                    div()
                        .class("ext-loading-copy")
                        .child(div().class("ext-loading-title").child(title.to_string()))
                        .child(div().class("ext-loading-subtitle").child(subtitle.to_string())),
                ),
        )
        .child(render_ext_skeleton_rows(rows))
}

fn render_ext_empty_state(
    id: &'static str,
    glyph: &str,
    title: &str,
    description: &str,
    hint: Option<String>,
) -> Div {
    let mut card = div()
        .id(id)
        .class("ext-empty-state")
        .child(div().class("ext-empty-icon").child(icons::icon(glyph)))
        .child(div().class("ext-empty-title").child(title.to_string()))
        .child(div().class("ext-empty-desc").child(description.to_string()));
    if let Some(hint) = hint {
        card = card.child(div().class("ext-empty-hint").child(hint));
    }
    card
}

fn open_external_uri(uri: &str) -> Result<(), String> {
    let target = validate_external_uri(uri)?;
    let mut command = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("open");
        c.arg(&target);
        c
    } else if cfg!(target_os = "windows") {
        // Avoid cmd.exe / shell invocation: URLs can contain shell
        // metacharacters. rundll32 passes the URL directly to the shell
        // protocol handler.
        let mut c = std::process::Command::new("rundll32.exe");
        c.args(["url.dll,FileProtocolHandler", &target]);
        c
    } else {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(&target);
        c
    };
    match command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => {
            // Reap the child on a detached thread so no zombie is left
            // behind and the caller never blocks.  This matches the
            // spawn_detached_child_reaper pattern in exthost.rs.
            spawn_detached_reaper(child);
            Ok(())
        }
        Err(err) => Err(format!("cannot launch external opener: {err}")),
    }
}

/// Kill (best effort) and wait for a child on a detached thread so callers
/// on the UI thread never block and no zombie is left behind.
fn spawn_detached_reaper(child: std::process::Child) {
    // Keep the child in a shared slot so a rare thread-spawn failure can
    // still reap it synchronously instead of leaking a zombie.
    let slot = Arc::new(Mutex::new(Some(child)));
    let waiter = slot.clone();
    let spawned = thread::Builder::new()
        .name("bucode-ext-reaper".into())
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VirtualKind {
    Missing,
    File,
    Dir,
}

#[derive(Clone, Debug)]
enum VirtualEntry {
    File(Vec<u8>),
    Dir,
    DeletedFile,
    DeletedDir,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CreateOutcome {
    Created,
    Overwritten,
    Skipped,
}

/// In-memory overlay used to preflight a workspace edit's file operations and
/// text edits before touching disk or open documents. Disk contents are read
/// lazily and only paths touched by the edit are materialized.
pub(super) struct VirtualFs {
    root: PathBuf,
    entries: HashMap<PathBuf, VirtualEntry>,
}

impl VirtualFs {
    pub(super) fn new(root: PathBuf) -> Self {
        let mut entries = HashMap::new();
        entries.insert(root.clone(), VirtualEntry::Dir);
        Self { root, entries }
    }

    fn kind(&self, path: &Path) -> VirtualKind {
        if let Some(entry) = self.entries.get(path) {
            return match entry {
                VirtualEntry::File(_) => VirtualKind::File,
                VirtualEntry::Dir => VirtualKind::Dir,
                VirtualEntry::DeletedFile | VirtualEntry::DeletedDir => VirtualKind::Missing,
            };
        }
        let mut ancestor = path.parent();
        while let Some(dir) = ancestor {
            if let Some(entry) = self.entries.get(dir) {
                match entry {
                    VirtualEntry::File(_) | VirtualEntry::DeletedFile => {
                        return VirtualKind::Missing;
                    }
                    VirtualEntry::DeletedDir => return VirtualKind::Missing,
                    VirtualEntry::Dir => {
                        return if path.is_dir() {
                            VirtualKind::Dir
                        } else if path.is_file() {
                            VirtualKind::File
                        } else {
                            VirtualKind::Missing
                        };
                    }
                }
            }
            if dir == self.root {
                break;
            }
            ancestor = dir.parent();
        }
        if path.is_dir() {
            VirtualKind::Dir
        } else if path.is_file() {
            VirtualKind::File
        } else {
            VirtualKind::Missing
        }
    }

    fn exists(&self, path: &Path) -> bool {
        self.kind(path) != VirtualKind::Missing
    }

    pub(super) fn read_file(&self, path: &Path) -> Result<Vec<u8>, String> {
        if let Some(entry) = self.entries.get(path) {
            return match entry {
                VirtualEntry::File(bytes) => Ok(bytes.clone()),
                _ => Err(format!("file not found: {}", path.display())),
            };
        }
        if self.kind(path) != VirtualKind::File {
            return Err(format!("file not found: {}", path.display()));
        }
        std::fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))
    }

    pub(super) fn write_file(&mut self, path: &Path, bytes: Vec<u8>) {
        if path != self.root {
            self.entries.insert(path.to_path_buf(), VirtualEntry::File(bytes));
        }
    }

    fn create_dir_all(&mut self, path: &Path) -> Result<(), String> {
        if !path.starts_with(&self.root) {
            return Err(format!("path escapes workspace: {}", path.display()));
        }
        let rel = path
            .strip_prefix(&self.root)
            .map_err(|_| format!("path escapes workspace: {}", path.display()))?;
        let mut current = self.root.clone();
        for component in rel.components() {
            current.push(component.as_os_str());
            match self.entries.get(&current) {
                Some(VirtualEntry::File(_)) => {
                    return Err(format!(
                        "cannot create directory over file: {}",
                        current.display()
                    ));
                }
                Some(VirtualEntry::Dir) | Some(VirtualEntry::DeletedDir) => {
                    self.entries.insert(current.clone(), VirtualEntry::Dir);
                }
                Some(VirtualEntry::DeletedFile) => {
                    self.entries.insert(current.clone(), VirtualEntry::Dir);
                }
                None => {
                    if current.exists() && current.is_file() {
                        return Err(format!(
                            "cannot create directory over file: {}",
                            current.display()
                        ));
                    }
                    if current.exists() && current.is_dir() {
                        // Existing disk directory: no explicit entry needed,
                        // but recording it lets ancestor checks stay simple.
                        self.entries.insert(current.clone(), VirtualEntry::Dir);
                    } else {
                        self.entries.insert(current.clone(), VirtualEntry::Dir);
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn create_file(
        &mut self,
        path: &Path,
        overwrite: bool,
        ignore_if_exists: bool,
    ) -> Result<CreateOutcome, String> {
        let outcome = match self.kind(path) {
            VirtualKind::Dir => {
                return Err(format!(
                    "cannot create file over directory: {}",
                    path.display()
                ));
            }
            VirtualKind::File => {
                if ignore_if_exists {
                    return Ok(CreateOutcome::Skipped);
                }
                if !overwrite {
                    return Err(format!("file already exists: {}", path.display()));
                }
                CreateOutcome::Overwritten
            }
            VirtualKind::Missing => CreateOutcome::Created,
        };
        if let Some(parent) = path.parent() {
            self.create_dir_all(parent)?;
        }
        self.write_file(path, Vec::new());
        Ok(outcome)
    }

    fn remove_subtree(&mut self, path: &Path) {
        self.entries
            .retain(|key, _| key != path && !key.starts_with(path));
        self.entries
            .insert(path.to_path_buf(), VirtualEntry::DeletedDir);
    }

    fn dir_is_empty(&self, path: &Path) -> Result<bool, String> {
        let mut seen: HashSet<PathBuf> = HashSet::new();
        if path.is_dir() {
            let read = std::fs::read_dir(path)
                .map_err(|e| format!("failed to read dir {}: {e}", path.display()))?;
            for entry in read {
                let entry = entry.map_err(|e| e.to_string())?;
                seen.insert(entry.path());
            }
        }
        for key in self.entries.keys() {
            if key != path && key.parent() == Some(path) {
                seen.insert(key.clone());
            }
        }
        Ok(seen.into_iter().all(|child| !self.exists(&child)))
    }

    pub(super) fn delete_path(
        &mut self,
        path: &Path,
        recursive: bool,
        ignore_if_not_exists: bool,
    ) -> Result<bool, String> {
        match self.kind(path) {
            VirtualKind::Missing => {
                if ignore_if_not_exists {
                    Ok(false)
                } else {
                    Err(format!("file not found: {}", path.display()))
                }
            }
            VirtualKind::File => {
                self.entries
                    .insert(path.to_path_buf(), VirtualEntry::DeletedFile);
                Ok(true)
            }
            VirtualKind::Dir => {
                if !recursive && !self.dir_is_empty(path)? {
                    return Err(format!("directory not empty: {}", path.display()));
                }
                self.remove_subtree(path);
                Ok(true)
            }
        }
    }

    fn collect_dir_children(
        &self,
        dir: &Path,
        base_old: &Path,
        dirs: &mut Vec<PathBuf>,
        files: &mut Vec<(PathBuf, Vec<u8>)>,
    ) -> Result<(), String> {
        let mut children: HashSet<PathBuf> = HashSet::new();
        if dir.is_dir() {
            let read = std::fs::read_dir(dir)
                .map_err(|e| format!("failed to read dir {}: {e}", dir.display()))?;
            for entry in read {
                let entry = entry.map_err(|e| e.to_string())?;
                let child = entry.path();
                let meta = std::fs::symlink_metadata(&child).map_err(|e| e.to_string())?;
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "cannot move directory containing symlink: {}",
                        child.display()
                    ));
                }
                children.insert(child);
            }
        }
        for key in self.entries.keys() {
            if key != dir && key.parent() == Some(dir) {
                children.insert(key.clone());
            }
        }
        for child in children {
            match self.kind(&child) {
                VirtualKind::Missing => {}
                VirtualKind::File => {
                    let bytes = self.read_file(&child)?;
                    let rel = child
                        .strip_prefix(base_old)
                        .map_err(|_| "internal path mismatch".to_string())?
                        .to_path_buf();
                    files.push((rel, bytes));
                }
                VirtualKind::Dir => {
                    let rel = child
                        .strip_prefix(base_old)
                        .map_err(|_| "internal path mismatch".to_string())?
                        .to_path_buf();
                    dirs.push(rel);
                    self.collect_dir_children(&child, base_old, dirs, files)?;
                }
            }
        }
        Ok(())
    }

    /// Returns `(renamed, replaced_existing)`.
    pub(super) fn rename_path(
        &mut self,
        old: &Path,
        new: &Path,
        overwrite: bool,
        ignore_if_exists: bool,
    ) -> Result<(bool, bool), String> {
        let old_kind = self.kind(old);
        if old_kind == VirtualKind::Missing {
            return Err(format!("file not found: {}", old.display()));
        }
        if old == new {
            return Ok((false, false));
        }
        if old_kind == VirtualKind::Dir && (new.starts_with(old) || old.starts_with(new)) {
            return Err(format!(
                "cannot rename directory into itself or its ancestor: {} -> {}",
                old.display(),
                new.display()
            ));
        }
        let mut replaced = false;
        if self.exists(new) {
            if ignore_if_exists {
                return Ok((false, false));
            }
            if !overwrite {
                return Err(format!(
                    "destination already exists: {}",
                    new.display()
                ));
            }
            replaced = true;
            self.remove_subtree(new);
        }
        if let Some(parent) = new.parent() {
            self.create_dir_all(parent)?;
        }
        match old_kind {
            VirtualKind::File => {
                let bytes = self.read_file(old)?;
                self.entries
                    .insert(old.to_path_buf(), VirtualEntry::DeletedFile);
                self.write_file(new, bytes);
            }
            VirtualKind::Dir => {
                let mut dirs = Vec::new();
                let mut files = Vec::new();
                self.collect_dir_children(old, old, &mut dirs, &mut files)?;
                self.remove_subtree(old);
                self.entries
                    .insert(new.to_path_buf(), VirtualEntry::Dir);
                for rel in dirs {
                    self.entries
                        .insert(new.join(rel), VirtualEntry::Dir);
                }
                for (rel, bytes) in files {
                    self.entries
                        .insert(new.join(rel), VirtualEntry::File(bytes));
                }
            }
            VirtualKind::Missing => unreachable!(),
        }
        Ok((true, replaced))
    }

}

/// Canonicalize a path for identity comparisons, resolving an existing
/// prefix through symlinks even after the leaf was deleted or moved.
pub(super) fn canonical_path_key(path: &Path) -> PathBuf {
    canonicalize_with_missing(path).unwrap_or_else(|_| lexical_normalize(path))
}

/// Paths whose open/closed state can affect a chat edit payload. File targets
/// are matched exactly, while delete/rename targets also cover any open
/// document beneath that path (a directory operation).
#[derive(Clone, Debug, Default)]
pub(super) struct ChatEditScope {
    exact_paths: Vec<PathBuf>,
    subtree_roots: Vec<PathBuf>,
}

impl ChatEditScope {
    pub(super) fn from_payload(
        edits: &[ExtWorkspaceTextEdit],
        file_operations: &[ExtFileOperation],
        root: Option<&Path>,
    ) -> Self {
        let mut scope = Self::default();
        for edit in edits {
            if let Some(key) = chat_edit_scope_key(&edit.path, root) {
                push_unique_path(&mut scope.exact_paths, key);
            }
        }
        for operation in file_operations {
            match operation {
                ExtFileOperation::Create { path, .. } => {
                    if let Some(key) = chat_edit_scope_key(path, root) {
                        push_unique_path(&mut scope.exact_paths, key);
                    }
                }
                ExtFileOperation::Delete { path, .. } => {
                    if let Some(key) = chat_edit_scope_key(path, root) {
                        push_unique_path(&mut scope.subtree_roots, key);
                    }
                }
                ExtFileOperation::Rename {
                    old_path, new_path, ..
                } => {
                    if let Some(key) = chat_edit_scope_key(old_path, root) {
                        push_unique_path(&mut scope.subtree_roots, key);
                    }
                    if let Some(key) = chat_edit_scope_key(new_path, root) {
                        push_unique_path(&mut scope.subtree_roots, key);
                    }
                }
            }
        }
        scope
    }

    pub(super) fn contains(&self, key: &Path) -> bool {
        self.exact_paths.iter().any(|path| path == key)
            || self
                .subtree_roots
                .iter()
                .any(|root| key == root || key.starts_with(root))
    }
}

fn push_unique_path(list: &mut Vec<PathBuf>, key: PathBuf) {
    if !list.iter().any(|existing| existing == &key) {
        list.push(key);
    }
}

fn chat_edit_scope_key(raw: &Path, root: Option<&Path>) -> Option<PathBuf> {
    if raw.as_os_str().is_empty() {
        return None;
    }
    let joined;
    let candidate = if raw.is_absolute() {
        raw
    } else if let Some(root) = root {
        joined = root.join(raw);
        joined.as_path()
    } else {
        return None;
    };
    Some(canonical_path_key(candidate))
}

/// Resolve a workspace-relative or absolute path and ensure the resulting
/// canonical path (including symlink resolution of existing ancestors) stays
/// inside the workspace root.
pub(super) fn resolve_workspace_edit_path(raw: &Path, root: &Path) -> Result<PathBuf, String> {
    if raw.as_os_str().is_empty() {
        return Err("empty file path".to_string());
    }
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        root.join(raw)
    };
    let canonical = canonicalize_with_missing(&joined)?;
    if canonical == root || !canonical.starts_with(root) {
        return Err(format!("path escapes workspace: {}", raw.display()));
    }
    Ok(canonical)
}

pub(super) fn emit_extension_fs_event(host: &Option<ExtensionHost>, kind: &str, path: &Path) {
    if let Some(host) = host {
        host.file_system_event(kind, path);
    }
}

/// Unique sibling path used to stage destructive file operations so a
/// partially applied workspace edit can restore overwritten or deleted data.
fn unique_backup_path(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static BACKUP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".to_string());
    loop {
        let n = BACKUP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".bucode-backup-{}-{n}-{name}",
            std::process::id()
        ));
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
}

fn remove_path_if_exists(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn stage_existing_path(path: &Path) -> Result<PathBuf, String> {
    let backup = unique_backup_path(path);
    std::fs::rename(path, &backup).map_err(|e| {
        format!(
            "failed to stage {} for rollback: {e}",
            path.display()
        )
    })?;
    Ok(backup)
}

fn restore_staged_path(backup: &Path, path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            format!(
                "rollback create parent {}: {e}",
                parent.display()
            )
        })?;
    }
    remove_path_if_exists(path).map_err(|e| {
        format!("rollback remove {}: {e}", path.display())
    })?;
    std::fs::rename(backup, path).map_err(|e| {
        format!(
            "rollback restore {} -> {}: {e}",
            backup.display(),
            path.display()
        )
    })
}

#[derive(Clone, Debug)]
enum FileOpUndo {
    None,
    CreatedFile { path: PathBuf },
    RestoreBackup { path: PathBuf, backup: PathBuf },
    Rename {
        old_path: PathBuf,
        new_path: PathBuf,
        replaced_backup: Option<PathBuf>,
    },
}

/// A committed file operation plus the state needed to undo it or clean up
/// its rollback backup after the whole edit succeeds.
#[derive(Clone, Debug)]
pub(super) struct CommittedFileOp {
    undo: FileOpUndo,
}

impl CommittedFileOp {
    pub(super) fn rollback(&self) -> Result<(), String> {
        match &self.undo {
            FileOpUndo::None => Ok(()),
            FileOpUndo::CreatedFile { path } => remove_path_if_exists(path)
                .map_err(|e| format!("rollback create (remove) {}: {e}", path.display())),
            FileOpUndo::RestoreBackup { path, backup } => {
                restore_staged_path(backup, path)
            }
            FileOpUndo::Rename {
                old_path,
                new_path,
                replaced_backup,
            } => {
                if std::fs::symlink_metadata(new_path).is_ok() {
                    if let Some(parent) = old_path.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| {
                            format!("rollback rename (parent) {}: {e}", parent.display())
                        })?;
                    }
                    std::fs::rename(new_path, old_path).map_err(|e| {
                        format!(
                            "rollback rename {} -> {}: {e}",
                            new_path.display(),
                            old_path.display()
                        )
                    })?;
                }
                if let Some(backup) = replaced_backup {
                    restore_staged_path(backup, new_path)?;
                }
                Ok(())
            }
        }
    }

    /// Remove rollback backups once the complete edit succeeded.
    pub(super) fn finish(&self) -> Result<(), String> {
        let backup = match &self.undo {
            FileOpUndo::RestoreBackup { backup, .. } => Some(backup),
            FileOpUndo::Rename {
                replaced_backup: Some(backup),
                ..
            } => Some(backup),
            _ => None,
        };
        if let Some(backup) = backup {
            remove_path_if_exists(backup).map_err(|e| {
                format!(
                    "failed to remove rollback backup {}: {e}",
                    backup.display()
                )
            })?;
        }
        Ok(())
    }
}

pub(super) fn commit_file_operation(op: &ResolvedFileOp) -> Result<CommittedFileOp, String> {
    match op {
        ResolvedFileOp::Create {
            path,
            overwrite,
            ignore_if_exists,
        } => {
            let existed = std::fs::symlink_metadata(path).is_ok();
            if existed {
                if *ignore_if_exists {
                    return Ok(CommittedFileOp {
                        undo: FileOpUndo::None,
                    });
                }
                if !*overwrite {
                    return Err(format!("file already exists: {}", path.display()));
                }
                if path.is_dir() {
                    return Err(format!(
                        "cannot create file over directory: {}",
                        path.display()
                    ));
                }
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
            }
            let backup = if existed {
                Some(stage_existing_path(path)?)
            } else {
                None
            };
            if let Err(error) = std::fs::write(path, b"") {
                if let Some(backup) = backup {
                    if let Err(restore_error) = restore_staged_path(&backup, path) {
                        return Err(format!(
                            "failed to create {}: {error}; {restore_error}",
                            path.display()
                        ));
                    }
                }
                return Err(format!("failed to create {}: {error}", path.display()));
            }
            Ok(CommittedFileOp {
                undo: match backup {
                    Some(backup) => FileOpUndo::RestoreBackup {
                        path: path.clone(),
                        backup,
                    },
                    None => FileOpUndo::CreatedFile {
                        path: path.clone(),
                    },
                },
            })
        }
        ResolvedFileOp::Delete {
            path,
            recursive: _,
            ignore_if_not_exists,
        } => {
            if std::fs::symlink_metadata(path).is_err() {
                if *ignore_if_not_exists {
                    return Ok(CommittedFileOp {
                        undo: FileOpUndo::None,
                    });
                }
                return Err(format!("file not found: {}", path.display()));
            }
            let backup = stage_existing_path(path)?;
            Ok(CommittedFileOp {
                undo: FileOpUndo::RestoreBackup {
                    path: path.clone(),
                    backup,
                },
            })
        }
        ResolvedFileOp::Rename {
            old_path,
            new_path,
            overwrite,
            ignore_if_exists,
        } => {
            if std::fs::symlink_metadata(old_path).is_err() {
                return Err(format!("file not found: {}", old_path.display()));
            }
            if old_path == new_path {
                return Ok(CommittedFileOp {
                    undo: FileOpUndo::None,
                });
            }
            let mut replaced_backup = None;
            if std::fs::symlink_metadata(new_path).is_ok() {
                if *ignore_if_exists {
                    return Ok(CommittedFileOp {
                        undo: FileOpUndo::None,
                    });
                }
                if !*overwrite {
                    return Err(format!(
                        "destination already exists: {}",
                        new_path.display()
                    ));
                }
                replaced_backup = Some(stage_existing_path(new_path)?);
            }
            if let Some(parent) = new_path.parent() {
                if let Err(error) = std::fs::create_dir_all(parent) {
                    if let Some(backup) = &replaced_backup {
                        let _ = restore_staged_path(backup, new_path);
                    }
                    return Err(format!("failed to create {}: {error}", parent.display()));
                }
            }
            if let Err(error) = std::fs::rename(old_path, new_path) {
                if let Some(backup) = &replaced_backup {
                    let _ = restore_staged_path(backup, new_path);
                }
                return Err(format!(
                    "failed to rename {} to {}: {error}",
                    old_path.display(),
                    new_path.display()
                ));
            }
            Ok(CommittedFileOp {
                undo: FileOpUndo::Rename {
                    old_path: old_path.clone(),
                    new_path: new_path.clone(),
                    replaced_backup,
                },
            })
        }
    }
}

pub(super) enum ResolvedFileOp {
    Create {
        path: PathBuf,
        overwrite: bool,
        ignore_if_exists: bool,
    },
    Delete {
        path: PathBuf,
        recursive: bool,
        ignore_if_not_exists: bool,
    },
    Rename {
        old_path: PathBuf,
        new_path: PathBuf,
        overwrite: bool,
        ignore_if_exists: bool,
    },
}

#[derive(Clone, Debug)]
pub(super) enum FileOpEffect {
    Create {
        path: PathBuf,
        outcome: CreateOutcome,
    },
    Delete {
        path: PathBuf,
        existed: bool,
    },
    Rename {
        old_path: PathBuf,
        new_path: PathBuf,
        replaced: bool,
    },
}

/// Follow a filesystem path through the simulated file-operation effects.
/// Returns `None` when a delete removes the path (and therefore any text edit
/// targeting it is invalid).
pub(super) fn rebase_path_through_effects(
    path: &Path,
    effects: &[FileOpEffect],
) -> Option<PathBuf> {
    let mut current = path.to_path_buf();
    for effect in effects {
        match effect {
            FileOpEffect::Delete {
                path,
                existed: true,
            } => {
                if current == *path || current.starts_with(path) {
                    return None;
                }
            }
            FileOpEffect::Rename {
                old_path, new_path, ..
            } => {
                if current == *old_path {
                    current = new_path.clone();
                } else if let Ok(rel) = current.strip_prefix(old_path) {
                    current = new_path.join(rel);
                }
            }
            _ => {}
        }
    }
    Some(current)
}

struct PlannedOpenEdits {
    path: PathBuf,
    edits: Vec<(Position, Position, String)>,
}

struct PlannedDiskWrite {
    path: PathBuf,
    content: String,
}

const MAX_EXT_TREE_DEPTH: usize = 64;
const MAX_EXT_TREE_ROWS: usize = 2048;
const MAX_EXT_TREE_ITEMS_PER_LEVEL: usize = 512;
const MAX_EXT_TREE_STRING_BYTES: usize = 1024;
const MAX_EXT_TREE_COMMAND_ARGS_BYTES: usize = 4096;
const MAX_WEBVIEW_MESSAGE_HISTORY: usize = 64;
const MAX_WEBVIEW_MESSAGE_LOG_BYTES: usize = 512;
const MAX_WEBVIEW_MESSAGE_BYTES: usize = 64 * 1024;
const WEBVIEW_LOG_MARKER: &str = "… [truncated]";

fn truncate_utf8_bytes(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    const MARKER: &str = "…";
    let mut end = max_bytes.saturating_sub(MARKER.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(MARKER);
    text
}

fn bound_ext_tree_string(value: String) -> String {
    truncate_utf8_bytes(value, MAX_EXT_TREE_STRING_BYTES)
}

fn bound_ext_tree_items(items: Vec<ExtTreeItem>) -> Vec<ExtTreeItem> {
    items
        .into_iter()
        .take(MAX_EXT_TREE_ITEMS_PER_LEVEL)
        .map(|mut item| {
            item.handle = bound_ext_tree_string(item.handle);
            item.label = bound_ext_tree_string(item.label);
            item.description = item.description.map(bound_ext_tree_string);
            item.tooltip = item.tooltip.map(bound_ext_tree_string);
            item.icon = item.icon.map(bound_ext_tree_string);
            item.id = item.id.map(bound_ext_tree_string);
            item.context_value = item.context_value.map(bound_ext_tree_string);
            item.resource_uri = item.resource_uri.map(bound_ext_tree_string);
            if let Some(command) = item.command.take() {
                let mut kept = Vec::new();
                let mut bytes = 0usize;
                for arg in command.arguments.into_iter().take(64) {
                    let len = serde_json::to_string(&arg)
                        .map(|text| text.len())
                        .unwrap_or(usize::MAX);
                    if bytes.saturating_add(len) > MAX_EXT_TREE_COMMAND_ARGS_BYTES {
                        break;
                    }
                    bytes = bytes.saturating_add(len);
                    kept.push(arg);
                }
                item.command = Some(crate::services::exthost::ExtTreeCommand {
                    command: bound_ext_tree_string(command.command),
                    title: bound_ext_tree_string(command.title),
                    arguments: kept,
                });
            }
            item
        })
        .collect()
}

struct LimitedJsonWriter {
    written: usize,
    limit: usize,
    exceeded: bool,
}

impl std::io::Write for LimitedJsonWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.written.saturating_add(data.len()) > self.limit {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "payload exceeds limit",
            ));
        }
        self.written += data.len();
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_within_limit(value: &Value, limit: usize) -> bool {
    let mut writer = LimitedJsonWriter {
        written: 0,
        limit,
        exceeded: false,
    };
    if serde_json::to_writer(&mut writer, value).is_err() || writer.exceeded {
        return false;
    }
    true
}

fn push_bounded_webview_history(queue: &mut Vec<Value>, message: Value) {
    if queue.len() >= MAX_WEBVIEW_MESSAGE_HISTORY {
        let drop = queue.len() + 1 - MAX_WEBVIEW_MESSAGE_HISTORY;
        queue.drain(..drop);
    }
    let message = if json_within_limit(&message, MAX_WEBVIEW_MESSAGE_BYTES) {
        message
    } else {
        Value::String(bound_webview_message_log(&message))
    };
    queue.push(message);
}

fn bound_webview_message_log(message: &Value) -> String {
    struct LogWriter {
        buf: Vec<u8>,
        limit: usize,
        exceeded: bool,
    }
    impl std::io::Write for LogWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            if self.buf.len() + data.len() > self.limit {
                let room = self.limit.saturating_sub(self.buf.len());
                self.buf.extend_from_slice(&data[..room.min(data.len())]);
                self.exceeded = true;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "log preview limit",
                ));
            }
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = LogWriter {
        buf: Vec::with_capacity(MAX_WEBVIEW_MESSAGE_LOG_BYTES.min(256)),
        limit: MAX_WEBVIEW_MESSAGE_LOG_BYTES,
        exceeded: false,
    };
    let _ = serde_json::to_writer(&mut writer, message);
    if !writer.exceeded {
        return String::from_utf8_lossy(&writer.buf).into_owned();
    }
    let mut end = writer
        .buf
        .len()
        .min(MAX_WEBVIEW_MESSAGE_LOG_BYTES.saturating_sub(WEBVIEW_LOG_MARKER.len()));
    while end > 0 && std::str::from_utf8(&writer.buf[..end]).is_err() {
        end -= 1;
    }
    let mut out = String::from_utf8_lossy(&writer.buf[..end]).into_owned();
    out.push_str(WEBVIEW_LOG_MARKER);
    out
}

/// Drop cached subtrees and handle mappings for nodes removed from a replaced
/// tree level, so long-lived views do not retain stale provider data.
fn prune_removed_tree_nodes(
    state: &mut super::ExtTreeViewState,
    old_nodes: &[super::ExtTreeItemNode],
    new_keys: &HashSet<String>,
    new_handles: &HashSet<String>,
    visited: &mut HashSet<String>,
) {
    let mut stack: Vec<String> = Vec::new();
    for node in old_nodes {
        // Drop the old handle mapping even when the key is retained: a
        // refreshed item usually gets a fresh handle, and keeping the old one
        // would leak one entry per refresh.
        if !new_handles.contains(&node.handle)
            && state
                .handle_keys
                .get(&node.handle)
                .is_some_and(|key| key == &node.key)
        {
            state.handle_keys.remove(&node.handle);
        }
        if new_keys.contains(&node.key) {
            continue;
        }
        stack.push(node.key.clone());
    }
    while let Some(key) = stack.pop() {
        if !visited.insert(key.clone()) {
            continue;
        }
        state.expanded.remove(&key);
        state.pending.remove(&key);
        let Some(children) = state.children.remove(&key) else {
            continue;
        };
        for child in children {
            if !new_handles.contains(&child.handle)
                && state
                    .handle_keys
                    .get(&child.handle)
                    .is_some_and(|mapped| mapped == &child.key)
            {
                state.handle_keys.remove(&child.handle);
            }
            if !new_keys.contains(&child.key) {
                stack.push(child.key);
            }
        }
    }
}

impl Workbench {
    /// Push enabled extensions' language/grammar contributions into the
    /// global language registry and reclassify already-open documents.
    fn register_extension_languages(&mut self) {
        // Most extension sets (theme-only, command-only) contribute no
        // languages or grammars. Skip the registry write lock and document
        // reclassification entirely in that case.
        let has_language_contributions = self
            .extensions
            .iter()
            .filter(|ext| ext.enabled)
            .any(|ext| !ext.languages.is_empty() || !ext.grammars.is_empty());
        if !has_language_contributions {
            return;
        }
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

    fn current_ext_scope(&self) -> Option<ExtHostScope> {
        let root = self.workspace.root.clone()?;
        Some(ExtHostScope {
            config_dir: self.config_dir.clone(),
            root,
        })
    }

    fn ext_scope_matches(&self, scope: &ExtHostScope, generation: u64) -> bool {
        self.config_dir == scope.config_dir
            && self.workspace.root.as_deref() == Some(scope.root.as_path())
            && ext_host_scope_states()
                .get(scope)
                .is_some_and(|state| state.generation == generation)
    }

    fn with_ext_scope_state<R>(&self, f: impl FnOnce(&mut ExtHostScopeState) -> R) -> Option<R> {
        let scope = self.current_ext_scope()?;
        let mut states = ext_host_scope_states();
        let state = states.entry(scope).or_default();
        Some(f(state))
    }

    fn reset_ext_scope_states_for_workspace(&self) -> Vec<(PathBuf, Vec<Diagnostic>)> {
        let mut states = ext_host_scope_states();
        let mut owned = Vec::new();
        for (scope, state) in states.iter_mut() {
            if scope.config_dir != self.config_dir {
                continue;
            }
            owned.extend(state.diagnostics.drain());
            state.generation = 0;
            state.attempts = 0;
            state.next_retry = None;
            state.scanned_no_extensions = false;
            state.pending_requests.clear();
            state.tree_requests.clear();
        }
        owned
    }

    fn clear_ext_scope_for_exit(&self) -> Vec<(PathBuf, Vec<Diagnostic>)> {
        let Some(scope) = self.current_ext_scope() else {
            return Vec::new();
        };
        let mut states = ext_host_scope_states();
        let state = states.entry(scope).or_default();
        state.generation = 0;
        state.attempts = state.attempts.saturating_add(1);
        state.next_retry = Some(Instant::now() + ext_retry_delay(state.attempts));
        state.pending_requests.clear();
        state.tree_requests.clear();
        state.diagnostics.drain().collect()
    }

    fn clear_ext_scope_for_start_failure(
        &self,
        scope: &ExtHostScope,
        generation: u64,
    ) -> Vec<(PathBuf, Vec<Diagnostic>)> {
        let mut states = ext_host_scope_states();
        let state = states.entry(scope.clone()).or_default();
        if state.generation == generation {
            state.generation = 0;
        }
        state.attempts = state.attempts.saturating_add(1);
        state.next_retry = Some(Instant::now() + ext_retry_delay(state.attempts));
        state.pending_requests.clear();
        state.tree_requests.clear();
        state.diagnostics.drain().collect()
    }

    fn remove_owned_diagnostics(&mut self, owned: Vec<(PathBuf, Vec<Diagnostic>)>) {
        for (key, diagnostics) in owned {
            if self.diagnostics.get(&key) == Some(&diagnostics) {
                self.diagnostics.remove(&key);
                self.diagnostic_counts_cache.set(None);
            }
        }
    }

    fn record_pending_request(&self, request_id: i64) {
        self.with_ext_scope_state(|state| {
            state.pending_requests.insert(request_id, Instant::now());
        });
    }

    fn clear_pending_request(&self, request_id: i64) {
        self.with_ext_scope_state(|state| {
            state.pending_requests.remove(&request_id);
        });
    }

    fn clear_pending_requests<I: IntoIterator<Item = i64>>(&self, ids: I) {
        self.with_ext_scope_state(|state| {
            for id in ids {
                state.pending_requests.remove(&id);
            }
        });
    }

    fn record_tree_expectation(&self, request_id: i64, view_id: &str, parent: Option<&str>) {
        self.with_ext_scope_state(|state| {
            state.tree_requests.insert(
                request_id,
                ExtTreeRequestExpectation {
                    view_id: view_id.to_string(),
                    parent: parent.map(str::to_string),
                },
            );
        });
    }

    fn take_tree_expectation(&self, request_id: i64) -> Option<ExtTreeRequestExpectation> {
        self.with_ext_scope_state(|state| state.tree_requests.remove(&request_id))
            .flatten()
    }

    fn clear_tree_expectations(&self, view_id: Option<&str>) {
        self.with_ext_scope_state(|state| match view_id {
            Some(view_id) => state.tree_requests.retain(|_, req| req.view_id != view_id),
            None => state.tree_requests.clear(),
        });
    }

    fn prune_pending_requests(&mut self) {
        // The common idle frame has no in-flight provider requests. Skip the
        // scope-state lock and path canonicalization entirely in that case.
        if self.ext_language_pending.is_empty()
            && self.ext_lang_pending.is_empty()
            && self.ext_inline_pending.is_empty()
        {
            return;
        }
        let now = Instant::now();
        let timestamps: HashMap<i64, Instant> = self
            .with_ext_scope_state(|state| state.pending_requests.clone())
            .unwrap_or_default();
        // Pending paths almost always come straight from an open document, so
        // match the raw path first and only canonicalize on a mismatch (e.g.
        // the document was closed or a symlink alias was used).
        let open_raw: Vec<&Path> = self
            .docs
            .iter()
            .filter_map(|open| open.doc.path.as_deref())
            .collect();
        let mut canonical_open: Option<HashSet<PathBuf>> = None;
        let mut open_matches = |path: &Path| -> bool {
            if open_raw.iter().any(|open| *open == path) {
                return true;
            }
            let canonical = canonical_open.get_or_insert_with(|| {
                open_raw.iter().map(|open| Self::diag_key(open)).collect()
            });
            canonical.contains(&Self::diag_key(path))
        };
        let stale = |request_id: i64| {
            timestamps
                .get(&request_id)
                .is_some_and(|at| now.saturating_duration_since(*at) > EXT_PENDING_TIMEOUT)
        };
        self.ext_language_pending.retain(|id, pending| {
            let path = Self::ext_language_pending_path(pending);
            open_matches(path) && !stale(*id)
        });
        self.ext_lang_pending.retain(|id, tag| {
            Self::lsp_request_tag_path(tag)
                .map(|path| open_matches(path))
                .unwrap_or(true)
                && !stale(*id)
        });
        self.ext_inline_pending
            .retain(|id, pending| open_matches(&pending.path) && !stale(*id));
        // Cap total outstanding requests, evicting the oldest entries.
        loop {
            let total = self.ext_language_pending.len()
                + self.ext_lang_pending.len()
                + self.ext_inline_pending.len();
            if total <= EXT_PENDING_LIMIT {
                break;
            }
            let mut oldest: Option<(i64, Option<Instant>)> = None;
            for id in self
                .ext_language_pending
                .keys()
                .chain(self.ext_lang_pending.keys())
                .chain(self.ext_inline_pending.keys())
            {
                let at = timestamps.get(id).copied();
                let replace = match oldest {
                    None => true,
                    Some((best_id, best_at)) => match (at, best_at) {
                        (Some(a), Some(b)) => a < b || (a == b && *id < best_id),
                        (None, Some(_)) => true,
                        (Some(_), None) => false,
                        (None, None) => *id < best_id,
                    },
                };
                if replace {
                    oldest = Some((*id, at));
                }
            }
            let Some((id, _)) = oldest else {
                break;
            };
            let mut removed_any = false;
            if self.ext_language_pending.remove(&id).is_some() {
                removed_any = true;
            }
            if self.ext_lang_pending.remove(&id).is_some() {
                removed_any = true;
            }
            if self.ext_inline_pending.remove(&id).is_some() {
                removed_any = true;
            }
            if !removed_any {
                break;
            }
        }
        // Drop timestamps for requests no longer tracked in any pending map.
        let language_pending = &self.ext_language_pending;
        let lang_pending = &self.ext_lang_pending;
        let inline_pending = &self.ext_inline_pending;
        self.with_ext_scope_state(|state| {
            state.pending_requests.retain(|id, _| {
                language_pending.contains_key(id)
                    || lang_pending.contains_key(id)
                    || inline_pending.contains_key(id)
            });
        });
    }

    fn ext_language_pending_path(pending: &ExtLanguagePending) -> &Path {
        match pending {
            ExtLanguagePending::Completion { path, .. }
            | ExtLanguagePending::Hover { path, .. }
            | ExtLanguagePending::Definition { path, .. }
            | ExtLanguagePending::References { path, .. }
            | ExtLanguagePending::DocumentSymbol { path, .. }
            | ExtLanguagePending::Formatting { path, .. }
            | ExtLanguagePending::FormattingRange { path, .. }
            | ExtLanguagePending::FoldingRanges { path, .. }
            | ExtLanguagePending::SemanticTokens { path, .. }
            | ExtLanguagePending::SignatureHelp { path, .. }
            | ExtLanguagePending::InlayHints { path, .. }
            | ExtLanguagePending::CodeLenses { path, .. } => path,
        }
    }

    fn lsp_request_tag_path(tag: &crate::services::lsp::LspRequestTag) -> Option<&Path> {
        use crate::services::lsp::LspRequestTag as Tag;
        Some(match tag {
            Tag::Completion { path, .. }
            | Tag::CompletionResolve { path, .. }
            | Tag::Hover { path, .. }
            | Tag::Definition { path, .. }
            | Tag::Formatting { path, .. }
            | Tag::RangeFormatting { path, .. }
            | Tag::DocumentSymbol { path, .. }
            | Tag::SignatureHelp { path, .. }
            | Tag::Rename { path, .. }
            | Tag::References { path, .. }
            | Tag::CodeAction { path, .. }
            | Tag::CodeActionResolve { path, .. }
            | Tag::DocumentHighlight { path, .. }
            | Tag::DocumentLink { path, .. }
            | Tag::OnTypeFormatting { path, .. }
            | Tag::SelectionRange { path, .. }
            | Tag::LinkedEditingRange { path, .. }
            | Tag::DocumentColor { path, .. }
            | Tag::FoldingRange { path, .. }
            | Tag::SemanticTokens { path, .. }
            | Tag::SemanticTokensDelta { path, .. }
            | Tag::InlayHints { path, .. }
            | Tag::InlayHintResolve { path, .. }
            | Tag::CodeLenses { path, .. }
            | Tag::CodeLensResolve { path, .. }
            | Tag::ColorPresentation { path, .. }
            | Tag::PrepareCallHierarchy { path, .. }
            | Tag::PrepareTypeHierarchy { path, .. } => path,
            Tag::WorkspaceSymbol { .. }
            | Tag::ExecuteCommand { .. }
            | Tag::CallHierarchyIncoming { .. }
            | Tag::CallHierarchyOutgoing { .. }
            | Tag::TypeHierarchySupertypes { .. }
            | Tag::TypeHierarchySubtypes { .. } => return None,
        })
    }

    pub(crate) fn respond_ext_ui(&mut self, request_id: i64, value: Value) {
        if let Some(host) = self.exthost.clone() {
            host.respond_ui(request_id, value);
        }
    }

    /// Cancel any in-flight extension QuickPick/InputBox/action prompts. The
    /// host resolves their promises with `undefined`/`null`.
    pub(crate) fn cancel_ext_ui_prompts(&mut self) {
        let mut request_ids: Vec<i64> = Vec::new();
        let mut had_prompt = false;
        if let Some(request) = self.ext_quick_pick.take() {
            request_ids.push(request.request_id);
            had_prompt = true;
        }
        if let Some(request_id) = self.ext_input_request.take() {
            request_ids.push(request_id);
            had_prompt = true;
        }
        let clear_overlay = match &self.overlay {
            Overlay::ExtPick(state) => {
                request_ids.push(state.request_id);
                had_prompt = true;
                true
            }
            Overlay::ExtInput(state) => {
                request_ids.push(state.request_id);
                had_prompt = true;
                true
            }
            Overlay::Input(state) if state.purpose == InputPurpose::ExtensionInput => {
                had_prompt = true;
                true
            }
            Overlay::Palette(state) if state.mode == PaletteMode::QuickPick => {
                had_prompt = true;
                true
            }
            _ => false,
        };
        if clear_overlay {
            self.overlay = Overlay::None;
        }
        if had_prompt {
            self.focus = FocusArea::Editor;
        }
        let mut seen = HashSet::new();
        for request_id in request_ids {
            if seen.insert(request_id) {
                self.respond_ext_ui(request_id, Value::Null);
            }
        }
    }

    fn push_ext_notification(
        &mut self,
        request_id: Option<i64>,
        level: &str,
        text: &str,
        actions: Vec<String>,
    ) {
        if let Some(request_id) = request_id {
            let duplicate_id = self
                .notifications
                .iter()
                .any(|note| note.request_id == Some(request_id))
                || self
                    .ext_notifications
                    .iter()
                    .any(|note| note.request_id == request_id);
            if duplicate_id {
                self.respond_ext_ui(request_id, Value::Null);
                return;
            }
        }
        if self.notification_is_suppressed(super::EXTENSION_NOTIFICATION_SOURCE, level, text) {
            if let Some(request_id) = request_id {
                self.respond_ext_ui(request_id, Value::Null);
            }
            return;
        }
        let duplicate = self.notifications.iter().any(|note| {
            note.level == level && note.text == text && note.actions == actions
        });
        if duplicate {
            if let Some(request_id) = request_id {
                self.respond_ext_ui(request_id, Value::Null);
            }
            return;
        }
        let show_toast = self
            .notification_center
            .should_show_toast(super::EXTENSION_NOTIFICATION_SOURCE, level);
        self.notification_counter = self.notification_counter.wrapping_add(1);
        let id = self.notification_counter;
        self.record_notification(
            id,
            request_id,
            level,
            text,
            "",
            super::EXTENSION_NOTIFICATION_SOURCE,
            actions.clone(),
        );
        if !show_toast {
            if let Some(request_id) = request_id {
                self.respond_ext_ui(request_id, Value::Null);
            }
            return;
        }
        self.notifications.push(ExtToastNotification {
            id,
            request_id,
            level: level.to_string(),
            text: text.to_string(),
            actions,
        });
        while self.notifications.len() > EXT_NOTIFICATION_LIMIT {
            let dropped = self.notifications.remove(0);
            if let Some(request_id) = dropped.request_id {
                self.respond_ext_ui(request_id, Value::Null);
            }
        }
    }

    fn push_ext_action_notification(&mut self, notification: ExtNotification) {
        let duplicate_id = self
            .notifications
            .iter()
            .any(|note| note.request_id == Some(notification.request_id))
            || self
                .ext_notifications
                .iter()
                .any(|note| note.request_id == notification.request_id);
        if duplicate_id {
            self.respond_ext_ui(notification.request_id, Value::Null);
            return;
        }
        if self.notification_is_suppressed(
            super::EXTENSION_NOTIFICATION_SOURCE,
            &notification.level,
            &notification.message,
        ) {
            self.respond_ext_ui(notification.request_id, Value::Null);
            return;
        }
        let duplicate = self.ext_notifications.iter().any(|note| {
            note.level == notification.level
                && note.message == notification.message
                && note.detail == notification.detail
                && note.items == notification.items
        });
        if duplicate {
            self.respond_ext_ui(notification.request_id, Value::Null);
            return;
        }
        let show_toast = self.notification_center.should_show_toast(
            super::EXTENSION_NOTIFICATION_SOURCE,
            &notification.level,
        );
        self.notification_counter = self.notification_counter.wrapping_add(1);
        let id = self.notification_counter;
        let actions: Vec<String> = notification
            .items
            .iter()
            .map(|item| {
                if item.label.is_empty() {
                    "OK".to_string()
                } else {
                    item.label.clone()
                }
            })
            .collect();
        self.record_notification(
            id,
            Some(notification.request_id),
            &notification.level,
            &notification.message,
            &notification.detail,
            super::EXTENSION_NOTIFICATION_SOURCE,
            actions,
        );
        if !show_toast {
            self.respond_ext_ui(notification.request_id, Value::Null);
            return;
        }
        self.ext_notifications.push(notification);
        while self.ext_notifications.len() > EXT_NOTIFICATION_LIMIT {
            let dropped = self.ext_notifications.remove(0);
            self.respond_ext_ui(dropped.request_id, Value::Null);
        }
    }

    fn cancel_pending_extension_notifications(&mut self) {
        let mut ids: Vec<i64> = Vec::new();
        for notification in self.ext_notifications.drain(..) {
            ids.push(notification.request_id);
        }
        for notification in self.notifications.drain(..) {
            if let Some(request_id) = notification.request_id {
                ids.push(request_id);
            }
        }
        let mut seen = HashSet::new();
        for id in ids {
            if seen.insert(id) {
                self.respond_ext_ui(id, Value::Null);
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

    #[allow(clippy::too_many_arguments)]
    fn open_ext_input_box(
        &mut self,
        request_id: i64,
        title: String,
        prompt: String,
        place_holder: String,
        value: String,
        password: bool,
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
        let cursor = value.chars().count();
        self.overlay = Overlay::Input(InputState {
            title,
            value,
            cursor,
            anchor: None,
            placeholder,
            purpose: InputPurpose::ExtensionInput,
            password,
            validation_message: None,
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
                    .child(icons::icon(icons::CLOSE)),
            );
            stack = stack.child(toast);
        }
        Some(stack)
    }

    fn teardown_extension_runtime(&mut self) {
        // Resolve pending UI requests before the host is dropped/shut down so
        // extension promises do not hang forever.
        self.cancel_ext_ui_prompts();
        self.cancel_pending_extension_notifications();
        if let Some(request_id) = self.debug.pending_ext_start_request.take() {
            self.send_debug_ack(
                request_id,
                false,
                Some("extension host stopped".into()),
                None,
            );
        }
        self.extensions.clear();
        self.extensions_revision = self.extensions_revision.wrapping_add(1);
        self.ext_commands.clear();
        self.ext_status_items.clear();
        self.ext_views.clear();
        self.ext_view_containers.clear();
        self.ext_view_collapsed.clear();
        self.ext_custom_icons.clear();
        self.ext_sidebar_container.clear();
        self.ext_panel_container = None;
        self.ext_secondary_container = None;
        self.focused_view = None;
        self.ext_context_keys.clear();
        self.ext_tree.clear();
        self.ext_webviews.clear();
        self.ext_webview_views.clear();
        self.ext_progress.clear();
        self.ext_notifications.clear();
        self.notifications.clear();
        self.context_menu = None;
        self.active_webview = None;
        self.ext_open_docs.clear();
        self.ext_active = None;
        self.ext_active_selection = None;
        self.ext_clipboard.clear();
        crate::model::syntax::clear_runtime_language_configurations();
        self.ext_terminals.clear();
        self.ext_terminal_id = None;
        self.ext_terminal_name = None;
        self.ext_debug_config_request = None;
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
    }

    pub(super) fn reset_exthost_for_workspace(&mut self) {
        let owned = self.reset_ext_scope_states_for_workspace();
        self.remove_owned_diagnostics(owned);
        self.teardown_extension_runtime();
        if let Some(host) = self.exthost.take() {
            host.shutdown();
        }
        self.exthost_root = None;
        self.exthost_ready = false;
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

    fn extensions_root(&self) -> PathBuf {
        self.extensions_dir
            .clone()
            .unwrap_or_else(|| self.config_dir.join("extensions"))
    }

    /// Start the Bun extension host once per workspace when an extensions
    /// directory with at least one extension folder exists.
    pub(super) fn ensure_exthost(&mut self, cx: &mut Context<Self>) {
        if self.disable_extensions {
            return;
        }
        let Some(root) = self.workspace.root.as_deref() else {
            return;
        };
        // Steady-state fast path: a host is already running for this root.
        // Skip per-frame path clones and the scope-state lock.
        if self.exthost.is_some() && self.exthost_root.as_deref() == Some(root) {
            return;
        }
        let root = root.to_path_buf();
        let scope = ExtHostScope {
            config_dir: self.config_dir.clone(),
            root: root.clone(),
        };
        // Workspace switched while a host from the previous root was alive:
        // retire it and clear its state/generation before considering the new
        // workspace.
        if let Some(old_root) = self.exthost_root.clone() {
            if old_root != root {
                let old_scope = ExtHostScope {
                    config_dir: self.config_dir.clone(),
                    root: old_root,
                };
                let owned = {
                    let mut states = ext_host_scope_states();
                    let state = states.entry(old_scope).or_default();
                    state.generation = 0;
                    state.pending_requests.clear();
                    state.tree_requests.clear();
                    state.diagnostics.drain().collect::<Vec<_>>()
                };
                self.remove_owned_diagnostics(owned);
                self.teardown_extension_runtime();
                if let Some(host) = self.exthost.take() {
                    host.shutdown();
                }
                self.exthost_root = None;
                self.exthost_ready = false;
            }
        }
        if self.exthost_root.as_deref() == Some(root.as_path()) && self.exthost.is_some() {
            return;
        }
        {
            let states = ext_host_scope_states();
            if let Some(state) = states.get(&scope) {
                if state.scanned_no_extensions {
                    return;
                }
                if let Some(next_retry) = state.next_retry {
                    if Instant::now() < next_retry {
                        return;
                    }
                }
            }
        }

        let candidates = if let Some(dir) = self.extensions_dir.clone() {
            vec![dir]
        } else {
            let mut candidates = vec![self.config_dir.join("extensions")];
            if crate::model::settings::trust_workspace_local_extensions(&self.config_dir) {
                candidates.push(root.join(".bucode").join("extensions"));
                candidates.push(root.join(".vscode").join("extensions"));
            }
            if self.config_dir == crate::model::settings::config_dir() {
                for dir in crate::services::exthost::vscode_extensions_dirs() {
                    if !candidates.contains(&dir) {
                        candidates.push(dir);
                    }
                }
            }
            candidates
        };
        let has_extension = candidates.iter().any(|dir| {
            dir.is_dir()
                && std::fs::read_dir(dir)
                    .map(|it| it.flatten().any(|e| e.path().is_dir()))
                    .unwrap_or(false)
        });
        if !has_extension {
            let mut states = ext_host_scope_states();
            let state = states.entry(scope).or_default();
            state.scanned_no_extensions = true;
            state.generation = 0;
            return;
        }
        let settings = crate::model::settings::raw_settings(&self.config_dir, Some(&root));
        let theme_kind = match self.active_color_theme.kind {
            crate::model::settings::Theme::Dark => "dark",
            crate::model::settings::Theme::Light => "light",
            crate::model::settings::Theme::HighContrast => "high-contrast",
        };
        let mut disabled = self.extension_state.effective_disabled_ids();
        for id in &self.disabled_extensions_cli {
            let id = id.trim().to_ascii_lowercase();
            if !id.is_empty() && !disabled.contains(&id) {
                disabled.push(id);
            }
        }
        let options = ExtensionHostOptions::default()
            .with_extensions_dirs(candidates)
            .with_workspace_root(root.clone())
            .with_settings(settings)
            .with_disabled_extensions(disabled)
            .with_storage_dir(self.config_dir.join("User"))
            .with_theme_kind(theme_kind)
            .with_workbench(true);
        let generation = ExtensionHost::next_generation();
        {
            let mut states = ext_host_scope_states();
            let state = states.entry(scope.clone()).or_default();
            state.generation = generation;
            state.scanned_no_extensions = false;
            state.next_retry = None;
            state.pending_requests.clear();
            state.tree_requests.clear();
        }
        let sender = cx.ui_sender();
        let weak = cx.weak_entity();
        let callback_scope = scope.clone();
        let callback: ExtHostEventCallback = Arc::new(move |event| {
            // Extension output can flood during startup (loggers, language
            // servers, bundled tools). Those lines only affect the Output
            // panel, so avoid forcing a full workbench repaint per line while
            // that panel is hidden.
            let quiet = matches!(
                event,
                ExtHostEvent::Log { .. } | ExtHostEvent::Output { .. }
            );
            let sender = sender.clone();
            let scope = callback_scope.clone();
            sender.send(move |app| {
                weak.update(app, |wb, cx| {
                    if wb.ext_scope_matches(&scope, generation) {
                        wb.on_exthost_event(event, cx);
                        if !quiet
                            || (wb.panel_visible && wb.panel_tab == PanelTab::Output)
                        {
                            cx.notify();
                        }
                    }
                });
            });
        });
        match ExtensionHost::start_with_generation(options, callback, generation) {
            Ok(host) => {
                self.exthost = Some(host);
                // Only record ownership of the root once the process actually
                // started; failed starts retry on backoff instead of staying
                // permanently "started".
                self.exthost_root = Some(root);
                self.exthost_ready = false;
            }
            Err(e) => {
                let owned = self.clear_ext_scope_for_start_failure(&scope, generation);
                self.remove_owned_diagnostics(owned);
                self.teardown_extension_runtime();
                self.exthost = None;
                self.exthost_root = None;
                self.exthost_ready = false;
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

    /// Whether any enabled view or container `when` clause references `key`.
    fn extension_views_reference_key(&self, key: &str) -> bool {
        self.extensions.iter().filter(|ext| ext.enabled).any(|ext| {
            ext.views.iter().any(|view| {
                (view.kind == "tree" || view.kind == "webview")
                    && view
                        .when
                        .as_deref()
                        .is_some_and(|when| when_mentions_key(when, key))
            }) || ext.view_containers.iter().any(|container| {
                container
                    .when
                    .as_deref()
                    .is_some_and(|when| when_mentions_key(when, key))
            })
        })
    }

    /// Rebuild registered glyphs for extension `contributes.icons` entries.
    /// Runs on host ready and when the active color theme kind changes, never
    /// per frame. Font files are validated and registered once per process.
    pub(super) fn rebuild_extension_custom_icons(&mut self) {
        let light = matches!(
            self.active_color_theme.kind,
            crate::model::settings::Theme::Light
        );
        let mut map = icons::CustomIconMap::new();
        for ext in self.extensions.iter().filter(|ext| extension_is_available(ext)) {
            let mut glyphs = HashMap::new();
            for icon in &ext.icons {
                if glyphs.len() >= 1024 {
                    break;
                }
                let id = icon.id.trim();
                if id.is_empty() || glyphs.contains_key(id) {
                    continue;
                }
                let definition = if light {
                    icon.light
                        .as_ref()
                        .or(icon.default_definition.as_ref())
                        .or(icon.dark.as_ref())
                } else {
                    icon.dark
                        .as_ref()
                        .or(icon.default_definition.as_ref())
                        .or(icon.light.as_ref())
                };
                let Some(definition) = definition else {
                    continue;
                };
                let Some(glyph) = icons::decode_font_character(&definition.font_character) else {
                    continue;
                };
                let Some(path) = crate::model::theme::resolve_theme_contribution_path(
                    &definition.font_path,
                    &ext.path,
                ) else {
                    continue;
                };
                let Some(family) = icons::register_custom_font(&path) else {
                    continue;
                };
                glyphs.insert(
                    id.to_string(),
                    icons::CustomIcon {
                        family,
                        glyph: glyph.to_string(),
                    },
                );
            }
            if !glyphs.is_empty() {
                map.insert(ext.id.clone(), glyphs);
            }
        }
        self.ext_custom_icons = map;
    }

    /// Rebuild the contributed tree/webview view lists from the current key
    /// context (including extension `setContext` keys) and container filters.
    fn refresh_extension_views(&mut self, reset_tree: bool) {
        let needs_context = self.extensions.iter().filter(|ext| ext.enabled).any(|ext| {
            ext.views.iter().any(|view| {
                (view.kind == "tree" || view.kind == "webview")
                    && view
                        .when
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|when| !when.is_empty())
            }) || ext.view_containers.iter().any(|container| {
                container
                    .when
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|when| !when.is_empty())
            })
        });
        let ctx = needs_context.then(|| self.key_context());
        let when_ok = |when: &Option<String>| {
            let Some(when) = when
                .as_deref()
                .map(str::trim)
                .filter(|when| !when.is_empty())
            else {
                return true;
            };
            match ctx.as_ref() {
                Some(ctx) => ctx.eval(when),
                None => true,
            }
        };
        // Two enabled extensions can contribute the same container or view id
        // (for example stable and insider builds of the same extension). Keep
        // one contribution so activity-bar items and view sections do not
        // duplicate or collide on DOM ids.
        let mut views: Vec<ViewContribution> = Vec::new();
        let mut seen_view_ids: HashSet<String> = HashSet::new();
        for ext in self.extensions.iter().filter(|ext| ext.enabled) {
            for view in &ext.views {
                if (view.kind == "tree" || view.kind == "webview")
                    && when_ok(&view.when)
                    && view.visibility.as_deref() != Some("hidden")
                {
                    let id = view.id.trim();
                    if !id.is_empty() && seen_view_ids.insert(id.to_string()) {
                        let mut view = view.clone();
                        let (icon, icon_name) = normalize_extension_icon(
                            view.icon.take(),
                            view.icon_name.as_deref(),
                            &ext.path,
                        );
                        view.icon = icon;
                        view.icon_name = icon_name;
                        views.push(view);
                    }
                }
            }
        }
        self.ext_views = views;
        let mut containers: Vec<ViewContainerContribution> = Vec::new();
        let mut seen_container_ids: HashSet<String> = HashSet::new();
        for ext in self.extensions.iter().filter(|ext| ext.enabled) {
            for container in &ext.view_containers {
                let id = container.id.trim();
                if id.is_empty()
                    || !when_ok(&container.when)
                    || !seen_container_ids.insert(id.to_string())
                {
                    continue;
                }
                if self
                    .ext_views
                    .iter()
                    .any(|view| view.container.trim() == id)
                {
                    let mut container = container.clone();
                    let (icon, icon_name) = normalize_extension_icon(
                        container.icon.take(),
                        container.icon_name.as_deref(),
                        &ext.path,
                    );
                    container.icon = icon;
                    container.icon_name = icon_name;
                    containers.push(container);
                }
            }
        }
        self.ext_view_containers = containers;
        // Drop selections for containers that disappeared (or moved to a
        // different workbench area) so the panel and secondary sidebar never
        // render stale contributions until a new selection is made.
        if self.ext_panel_container.as_deref().is_some_and(|id| {
            !self
                .ext_view_containers
                .iter()
                .any(|container| container.id == id && container.location == "panel")
        }) {
            self.ext_panel_container = None;
        }
        if self.ext_secondary_container.as_deref().is_some_and(|id| {
            !self.ext_view_containers.iter().any(|container| {
                container.id == id && container.location == "secondarySidebar"
            })
        }) {
            self.ext_secondary_container = None;
        }
        if reset_tree {
            self.clear_tree_expectations(None);
            self.ext_tree.clear();
            self.ext_webview_views.clear();
        } else {
            let views = &self.ext_views;
            let removed_tree_ids: Vec<String> = self
                .ext_tree
                .keys()
                .filter(|id| {
                    !views
                        .iter()
                        .any(|view| view.kind == "tree" && view.id == **id)
                })
                .cloned()
                .collect();
            if !removed_tree_ids.is_empty() {
                self.ext_tree.retain(|id, _| {
                    views
                        .iter()
                        .any(|view| view.kind == "tree" && view.id == *id)
                });
                for view_id in removed_tree_ids {
                    self.clear_tree_expectations(Some(&view_id));
                }
            }
            if !self.ext_webview_views.is_empty() {
                self.ext_webview_views.retain(|id, _| {
                    views
                        .iter()
                        .any(|view| view.kind == "webview" && view.id == *id)
                });
            }
        }
        let views = &self.ext_views;
        for view in views.iter().filter(|view| view.kind == "tree") {
            self.ext_tree
                .entry(view.id.clone())
                .or_insert_with(|| super::ExtTreeViewState {
                    view_id: view.id.clone(),
                    ..Default::default()
                });
        }
        self.normalize_extension_sidebar_selection();
    }

    /// Reveal the container that owns `view_id` and optionally move keyboard
    /// focus there (synthetic `<viewId>.focus` and `webviewView.show()`).
    pub(super) fn focus_extension_view(
        &mut self,
        view_id: &str,
        preserve_focus: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(container) = self
            .ext_views
            .iter()
            .find(|view| view.id == view_id)
            .map(|view| view.container.clone())
        else {
            return;
        };
        self.focus_extension_container(&container, preserve_focus, cx);
        if !preserve_focus {
            self.focused_view = Some(view_id.to_string());
            cx.notify();
        }
    }

    /// Reveal a contributed or built-in view container in whichever workbench
    /// area it lives: activity bar side bar, panel, or secondary side bar.
    pub(super) fn focus_extension_container(
        &mut self,
        container_id: &str,
        preserve_focus: bool,
        cx: &mut Context<Self>,
    ) {
        let container_id = container_id.trim();
        if container_id.is_empty() {
            return;
        }
        if !preserve_focus {
            self.focused_view = None;
        }
        match container_id {
            "explorer" => {
                self.sidebar = SidebarView::Explorer;
                self.sidebar_visible = true;
                if !preserve_focus {
                    self.focus = FocusArea::Explorer;
                }
            }
            "search" => {
                self.sidebar = SidebarView::Search;
                self.sidebar_visible = true;
                if !preserve_focus {
                    self.focus = FocusArea::Search;
                }
            }
            "scm" => {
                self.sidebar = SidebarView::SourceControl;
                self.sidebar_visible = true;
                if !preserve_focus {
                    self.focus = FocusArea::Explorer;
                }
                self.refresh_git(cx);
            }
            "debug" | "run" => {
                self.sidebar = SidebarView::Run;
                self.sidebar_visible = true;
                if !preserve_focus {
                    self.focus = FocusArea::Explorer;
                }
                self.reload_debug_configs();
            }
            "extensions" => {
                self.sidebar = SidebarView::Extensions;
                self.sidebar_visible = true;
                if !preserve_focus {
                    self.focus = FocusArea::ExtensionsSearch;
                }
            }
            "terminal" => {
                self.panel_visible = true;
                self.panel_tab = PanelTab::Terminal;
                if !preserve_focus {
                    self.ensure_terminal(cx);
                    self.focus = FocusArea::Terminal;
                }
            }
            _ => {
                let Some(container) = self
                    .ext_view_containers
                    .iter()
                    .find(|container| container.id == container_id)
                    .cloned()
                else {
                    return;
                };
                match container.location.as_str() {
                    "panel" => {
                        self.ext_panel_container = Some(container.id);
                        self.panel_tab = PanelTab::Extension;
                        self.panel_visible = true;
                        if !preserve_focus
                            && matches!(
                                self.focus,
                                FocusArea::Terminal | FocusArea::DebugConsole | FocusArea::Chat
                            )
                        {
                            self.focus = FocusArea::Editor;
                        }
                    }
                    "secondarySidebar" => {
                        self.ext_secondary_container = Some(container.id);
                        self.chat_sidebar_visible = true;
                        if !preserve_focus {
                            self.focus = FocusArea::Chat;
                        }
                    }
                    _ => {
                        self.sidebar = SidebarView::ExtensionView;
                        self.ext_sidebar_container = container.id;
                        self.sidebar_visible = true;
                        if !preserve_focus {
                            self.focus = FocusArea::Explorer;
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    fn extension_sidebar_container_valid(&self, id: &str) -> bool {
        !id.is_empty()
            && self.ext_view_containers.iter().any(|container| {
                container.id == id
                    && (container.location.is_empty() || container.location == "activitybar")
            })
    }

    /// Keep a still-valid selected extension container across host restarts,
    /// but never show an arbitrary contributed container (for example Python)
    /// when a restored `ExtensionView` selection has no container id.
    pub(super) fn normalize_extension_sidebar_selection(&mut self) {
        if self.extension_sidebar_container_valid(&self.ext_sidebar_container) {
            return;
        }
        self.ext_sidebar_container = self
            .ext_view_containers
            .iter()
            .find(|container| {
                container.location.is_empty() || container.location == "activitybar"
            })
            .map(|container| container.id.clone())
            .unwrap_or_default();
        if self.sidebar == SidebarView::ExtensionView {
            self.sidebar = SidebarView::Extensions;
        }
    }

    pub(super) fn on_exthost_ready(
        &mut self,
        extensions: Vec<ExtensionInfo>,
        commands: Vec<CommandContribution>,
    ) {
        let extensions = dedupe_extensions_by_id(extensions);
        self.extensions = extensions;
        self.extensions_revision = self.extensions_revision.wrapping_add(1);
        if self.chat_participant.is_some()
            || self.extensions.iter().any(|ext| {
                ext.enabled
                    && ext
                        .chat_participants
                        .iter()
                        .any(|participant| !participant.id.is_empty())
            })
        {
            self.sync_chat_participants();
        }
        self.ext_context_keys.clear();
        let key_warnings = self.rebuild_keymap();
        if !key_warnings.is_empty() {
            self.push_output(format!("Keybindings: {}", key_warnings.join("; ")));
        }
        let availability: HashMap<String, bool> = self
            .extensions
            .iter()
            .map(|ext| {
                (
                    ext.id.trim().to_ascii_lowercase(),
                    extension_is_available(ext),
                )
            })
            .collect();
        self.ext_commands = commands
            .into_iter()
            .filter(|cmd| match cmd.extension.as_deref() {
                Some(ext_id) => availability
                    .get(&ext_id.trim().to_ascii_lowercase())
                    .copied()
                    .unwrap_or(false),
                None => true,
            })
            .collect();
        self.exthost_ready = true;
        self.rebuild_extension_custom_icons();
        self.with_ext_scope_state(|state| {
            state.attempts = 0;
            state.next_retry = None;
            state.tree_requests.clear();
        });
        self.push_output(format!(
            "extension host ready: {} extension(s), {} command(s)",
            self.extensions.len(),
            self.ext_commands.len()
        ));
        self.register_extension_languages();
        self.refresh_extension_views(true);
        self.ext_open_docs.clear();
        self.ext_active = None;
        self.ext_active_selection = None;
        self.ext_clipboard.clear();
        self.ext_terminals.clear();
        self.ext_terminal_id = None;
        self.ext_terminal_name = None;
        self.reset_extension_folds();
        let has_theme_contributions = self.extensions.iter().any(|ext| {
            ext.enabled
                && (ext
                    .themes
                    .iter()
                    .any(|theme| !theme.path.as_os_str().is_empty())
                    || ext
                        .icon_themes
                        .iter()
                        .any(|theme| !theme.path.as_os_str().is_empty()))
        });
        if has_theme_contributions
            || !self.extension_color_themes.is_empty()
            || !self.extension_icon_themes.is_empty()
        {
            self.load_extension_themes();
        }
        self.sync_exthost_documents();
    }

    pub(super) fn on_exthost_event(&mut self, event: ExtHostEvent, cx: &mut Context<Self>) {
        match event {
            ExtHostEvent::Ready {
                extensions,
                commands,
            } => {
                self.on_exthost_ready(extensions, commands);
            }
            ExtHostEvent::ExtensionFailed { id, error } => {
                let mut changed = false;
                for ext in &mut self.extensions {
                    if ext.id.trim().eq_ignore_ascii_case(id.trim()) {
                        ext.failed = true;
                        ext.failed_reason = Some(error.clone());
                        changed = true;
                    }
                }
                self.ext_commands.retain(|cmd| {
                    cmd.extension
                        .as_deref()
                        .is_none_or(|ext_id| !ext_id.trim().eq_ignore_ascii_case(id.trim()))
                });
                if changed {
                    cx.notify();
                }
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
                password,
            } => {
                self.open_ext_input_box(
                    request_id,
                    title,
                    prompt,
                    place_holder,
                    value,
                    password,
                    cx,
                );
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
                    self.push_ext_action_notification(ExtNotification {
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
                        cursor: 0,
                        anchor: None,
                        filtered: (0..items.len()).collect(),
                        selected: 0,
                        can_pick_many: if is_message { false } else { can_pick_many },
                        checked: items.iter().map(|item| item.picked).collect(),
                        items,
                    };
                    if let Some(first) = state.checked.iter().position(|checked| *checked) {
                        state.selected = first;
                    }
                    self.cancel_ext_ui_prompts();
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
                    let cursor = value.chars().count();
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
                        cursor,
                        anchor: None,
                        password,
                        validation_message: validation_message.filter(|m| !m.is_empty()),
                        can_select_many,
                    };
                    self.cancel_ext_ui_prompts();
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
                location,
                cancellable,
            } => {
                let show_status = location != "notification";
                self.ext_progress.insert(
                    request_id,
                    ExtProgressState {
                        title: title.clone(),
                        message: String::new(),
                        value: None,
                        cancellable,
                        location,
                    },
                );
                if show_status {
                    self.status_message = Some(if title.is_empty() {
                        "Working…".to_string()
                    } else {
                        title
                    });
                }
            }
            ExtHostEvent::ProgressUpdate {
                request_id,
                message,
                value,
            } => {
                let mut label = None;
                let mut show_status = true;
                if let Some(progress) = self.ext_progress.get_mut(&request_id) {
                    show_status = progress.location != "notification";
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
                if show_status {
                    if let Some(label) = label {
                        self.status_message = Some(label);
                    }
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
                alignment,
                priority,
                color,
                background_color,
                name,
                accessibility_information,
                severity,
                busy,
            } => {
                if visible {
                    let text = super::statusbar::bound_status_item_text(&text);
                    let tooltip = tooltip.or_else(|| {
                        accessibility_information
                            .map(|info| info.label)
                            .filter(|label| !label.is_empty())
                    });
                    self.ext_status_items.insert(
                        id,
                        super::ExtStatusItem {
                            text,
                            tooltip,
                            command,
                            visible,
                            alignment,
                            priority,
                            color,
                            background_color,
                            name,
                            severity,
                            busy,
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
                self.clear_ext_command_status(request_id);
                if self.debug_command_input_result(request_id, ok, error.clone(), result, cx) {
                    return;
                }
                if !ok {
                    let msg = error.unwrap_or_else(|| "unknown error".into());
                    let lines = super::statusbar::command_error_log_lines(&msg);
                    let already_logged = self
                        .lsp_output
                        .last()
                        .is_some_and(|last| lines.last() == Some(last));
                    if !already_logged {
                        for line in lines {
                            self.push_output(line);
                        }
                    }
                    let summary = super::statusbar::command_error_summary(&msg);
                    self.push_ext_notification(None, "error", &summary, Vec::new());
                }
            }
            ExtHostEvent::Output { channel, text } => {
                self.write_output_channel(&channel, &text);
            }
            ExtHostEvent::Diagnostics { path, diagnostics } => {
                let key = Self::diag_key(&path);
                if diagnostics.is_empty() {
                    let previous = self.with_ext_scope_state(|state| state.diagnostics.remove(&key))
                        .flatten();
                    if let Some(previous) = previous {
                        if self.diagnostics.get(&key) == Some(&previous) {
                            self.diagnostics.remove(&key);
                            self.diagnostic_counts_cache.set(None);
                        }
                    } else if self.diagnostics.contains_key(&key) {
                        // An extension explicitly cleared diagnostics but we
                        // never recorded ownership (e.g. after reload); keep
                        // LSP-owned diagnostics rather than clearing them.
                    }
                } else {
                    let converted: Vec<Diagnostic> = diagnostics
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
                    self.with_ext_scope_state(|state| {
                        state.diagnostics.insert(key.clone(), converted.clone());
                    });
                    self.diagnostics.insert(key, converted);
                    self.diagnostic_counts_cache.set(None);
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
                if !key.is_empty() && self.ext_context_keys.get(&key) != Some(&value) {
                    let affects_views = self.extension_views_reference_key(&key);
                    self.ext_context_keys.insert(key, value);
                    if affects_views {
                        self.refresh_extension_views(false);
                    }
                    cx.notify();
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
                self.clear_tree_expectations(Some(&view_id));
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
                request_id,
                view_id,
                parent,
                items,
                error,
            } => {
                let Some(expected) = self.take_tree_expectation(request_id) else {
                    return;
                };
                if expected.view_id != view_id {
                    return;
                }
                let effective_parent = if error.is_some() {
                    // host.js emits treeError with parent:null even for child
                    // requests; route the error to the requested parent.
                    expected.parent
                } else {
                    if expected.parent != parent {
                        return;
                    }
                    parent
                };
                self.on_ext_tree_children(&view_id, effective_parent, items, error, cx);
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
                self.show_global_webview(&panel_id);
                self.status_message = Some(format!("Opened webview: {title}"));
                self.push_output(format!("[webview {panel_id}] created '{title}'"));
            }
            ExtHostEvent::WebviewUpdate { panel_id, html } => {
                let had_more = html.len() > super::webview::MAX_WEBVIEW_HTML_BYTES;
                let html = super::webview::bound_webview_html(html);
                if had_more {
                    self.push_output(format!(
                        "[webview {panel_id}] HTML exceeded {} bytes and was truncated",
                        super::webview::MAX_WEBVIEW_HTML_BYTES
                    ));
                }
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
                    self.show_global_webview(&panel_id);
                }
            }
            ExtHostEvent::WebviewPostMessage { panel_id, message } => {
                let summary = bound_webview_message_log(&message);
                if let Some(panel) = self.ext_webviews.get_mut(&panel_id) {
                    push_bounded_webview_history(&mut panel.received_messages, message);
                }
                // Message chatter stays in the panel's own status strip and
                // the Output log; the global status bar must not be replaced
                // by every webview RPC payload.
                self.push_output(format!("[webview {panel_id}] {summary}"));
            }
            ExtHostEvent::WebviewReveal { panel_id } => {
                if self.ext_webviews.contains_key(&panel_id) {
                    self.show_global_webview(&panel_id);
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
                let had_more = html.len() > super::webview::MAX_WEBVIEW_HTML_BYTES;
                let html = super::webview::bound_webview_html(html);
                if had_more {
                    self.push_output(format!(
                        "[webview view {view_id}] HTML exceeded {} bytes and was truncated",
                        super::webview::MAX_WEBVIEW_HTML_BYTES
                    ));
                }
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
                let summary = bound_webview_message_log(&message);
                if let Some(view) = self.ext_webview_views.get_mut(&view_id) {
                    push_bounded_webview_history(&mut view.received_messages, message);
                }
                // Same for webview views: the view renders its own bounded
                // message strip and Output logs the traffic.
                self.push_output(format!("[webview view {view_id}] {summary}"));
            }
            ExtHostEvent::WebviewViewShow { view_id } => {
                self.focus_extension_view(&view_id, false, cx);
            }
            ExtHostEvent::FocusView {
                view_id,
                preserve_focus,
            } => {
                self.focus_extension_view(&view_id, preserve_focus, cx);
            }
            ExtHostEvent::FocusViewContainer {
                container_id,
                preserve_focus,
            } => {
                self.focus_extension_container(&container_id, preserve_focus, cx);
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
                    self.clear_pending_request(request_id);
                    self.on_inline_completion_response(pending, matched, ok, result, error);
                    return;
                }
                if let Some(pending) = self.ext_language_pending.remove(&request_id) {
                    self.clear_pending_request(request_id);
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
                self.clear_pending_request(request_id);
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
                self.on_lsp_response(tag, response, cx);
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
                view_type,
            } => {
                let target = self.ext_resolved_path(&path);
                let prior_focus = self.focus;
                let mut error = None;
                if target.is_file() {
                    if self.load_file_with_view_type(&target, view_type.as_deref()) {
                        if selection.is_some() && self.active_webview.is_none() {
                            if let Some(selection) = selection {
                                if let Some(idx) = self.ext_doc_index(&target) {
                                    self.with_cursor_history(|this| {
                                        let doc = &this.docs[idx].doc;
                                        let anchor =
                                            Self::doc_position_from_ext(doc, selection.anchor);
                                        let active =
                                            Self::doc_position_from_ext(doc, selection.active);
                                        this.docs[idx].doc.set_selection(anchor, active);
                                    });
                                }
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
                        error = Some(
                            self.status_message
                                .clone()
                                .unwrap_or_else(|| format!("cannot open {}", target.display())),
                        );
                    }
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
                channel,
                preserve_focus,
            } => {
                self.select_output_channel(&channel);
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
                if let Some(previous) = self.debug.pending_ext_start_request.take() {
                    if previous != request_id {
                        self.send_debug_ack(
                            previous,
                            false,
                            Some("superseded by a newer debug start request".into()),
                            None,
                        );
                    }
                }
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
                        // Deferred until inputs/provider/preLaunchTask/descriptor
                        // resolve; the success or failure path acks this id.
                        self.debug.pending_ext_start_request = Some(request_id);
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
            ExtHostEvent::ChatOpen {
                query,
                is_partial_query,
                preserve_input,
                mode,
                previous_requests,
            } => {
                self.chat_open_with_options(
                    query,
                    is_partial_query,
                    preserve_input,
                    mode,
                    previous_requests,
                    cx,
                );
            }
            ExtHostEvent::InlineChatStart {
                message,
                auto_send,
                initial_range,
                initial_selection,
                position,
                attachments,
            } => {
                self.inline_chat_start(
                    message,
                    auto_send,
                    initial_range,
                    initial_selection,
                    position,
                    attachments,
                    cx,
                );
            }
            ExtHostEvent::ChatPart { request_id, part } => {
                if self.is_inline_chat_request(request_id) {
                    self.on_inline_chat_part(request_id, part);
                } else {
                    self.on_chat_part(request_id, part);
                }
            }
            ExtHostEvent::ChatFollowups { request_id, items } => {
                if self.is_inline_chat_request(request_id) {
                    self.on_inline_chat_followups(request_id, items);
                } else {
                    self.on_chat_followups(request_id, items);
                }
            }
            ExtHostEvent::ChatDone {
                request_id,
                ok,
                error,
                cancelled,
                metadata: _,
            } => {
                if self.is_inline_chat_request(request_id) {
                    self.on_inline_chat_done(request_id, ok, error, cancelled);
                } else {
                    self.on_chat_done(request_id, ok, error, cancelled);
                }
            }
            ExtHostEvent::Exited { code } => {
                let owned = self.clear_ext_scope_for_exit();
                self.remove_owned_diagnostics(owned);
                self.teardown_extension_runtime();
                self.exthost = None;
                self.exthost_root = None;
                self.exthost_ready = false;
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
                                .child(icons::icon(icons::CLOSE)),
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
            let nodes: Vec<super::ExtTreeItemNode> = bound_ext_tree_items(items)
                .into_iter()
                .map(super::ExtTreeItemNode::from_contribution)
                .collect();
            let new_handles: HashSet<String> =
                nodes.iter().map(|node| node.handle.clone()).collect();
            let new_keys: HashSet<String> =
                nodes.iter().map(|node| node.key.clone()).collect();
            let parent_key = parent
                .as_ref()
                .and_then(|handle| state.handle_keys.get(handle).cloned());
            if let Some(key) = parent_key.clone() {
                state.pending.remove(&key);
                let old = state.children.insert(key.clone(), nodes.clone());
                let mut pruned = HashSet::new();
                prune_removed_tree_nodes(
                    state,
                    old.as_deref().unwrap_or(&[]),
                    &new_keys,
                    &new_handles,
                    &mut pruned,
                );
            } else if parent.is_none() {
                let old = std::mem::take(&mut state.roots);
                state.roots = nodes.clone();
                state.requested = true;
                state.pending.clear();
                let mut pruned = HashSet::new();
                prune_removed_tree_nodes(
                    state,
                    &old,
                    &new_keys,
                    &new_handles,
                    &mut pruned,
                );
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
        if !host.request_tree_children(view_id, parent.as_deref(), request_id) {
            return;
        }
        self.record_tree_expectation(request_id, view_id, parent.as_deref());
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

    /// Focus a contributed webview view after a click, moving keyboard focus
    /// to the area that hosts its container.
    pub(super) fn focus_webview_view(&mut self, view_id: &str, cx: &mut Context<Self>) {
        self.focused_view = Some(view_id.to_string());
        let Some(container) = self
            .ext_views
            .iter()
            .find(|view| view.id == view_id)
            .map(|view| view.container.clone())
        else {
            cx.notify();
            return;
        };
        match container.as_str() {
            "explorer" | "scm" | "debug" | "run" => {
                self.focus = FocusArea::Explorer;
            }
            "search" => {
                self.focus = FocusArea::Search;
            }
            other => {
                let location = self
                    .ext_view_containers
                    .iter()
                    .find(|candidate| candidate.id == other)
                    .map(|candidate| candidate.location.as_str())
                    .unwrap_or("");
                match location {
                    "secondarySidebar" => self.focus = FocusArea::Chat,
                    "panel" => {}
                    _ => self.focus = FocusArea::Explorer,
                }
            }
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
            push_bounded_webview_history(&mut view.sent_messages, message.clone());
        }
        host.webview_view_message(view_id, message);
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
            push_bounded_webview_history(&mut panel.sent_messages, message.clone());
        }
        host.webview_message(panel_id, message);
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
        self.show_global_webview(panel_id);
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
        self.prune_pending_requests();
        if !self.exthost_ready {
            return;
        }
        let Some(host) = self.exthost.clone() else {
            return;
        };
        // Fast path: check whether every open document is already present in
        // the host at its current version with no stale host-only documents.
        // This avoids building a path set or cloning paths on idle frames.
        let mut all_docs_synced = true;
        for open in &self.docs {
            let Some(path) = open.doc.path.as_deref() else {
                continue;
            };
            if self.ext_open_docs.get(path).copied() != Some(open.doc.version) {
                all_docs_synced = false;
                break;
            }
        }
        let host_has_stale = all_docs_synced
            && self.ext_open_docs.keys().any(|path| {
                !self
                    .docs
                    .iter()
                    .any(|open| open.doc.path.as_deref() == Some(path.as_path()))
            });
        if !all_docs_synced || host_has_stale {
            let closed: Vec<PathBuf> = self
                .ext_open_docs
                .keys()
                .filter(|path| {
                    !self
                        .docs
                        .iter()
                        .any(|open| open.doc.path.as_deref() == Some(path.as_path()))
                })
                .cloned()
                .collect();
            for path in closed {
                if host.did_close(path.clone()) {
                    self.ext_open_docs.remove(&path);
                }
            }
            for open in &self.docs {
                let Some(path) = open.doc.path.as_deref() else {
                    continue;
                };
                let version = open.doc.version;
                let previous = match self.ext_open_docs.get(path) {
                    Some(&latest) if latest == version => continue,
                    Some(&latest) => Some(latest),
                    None => None,
                };
                let ver = version as i64;
                let sent = if let Some(previous) = previous {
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
                        host.did_change_incremental(path.to_path_buf(), ext_changes, ver)
                    } else {
                        host.did_change(path.to_path_buf(), open.doc.text(), ver)
                    }
                } else {
                    let lang = open
                        .doc
                        .language
                        .lsp_id()
                        .unwrap_or("plaintext")
                        .to_string();
                    host.did_open(path.to_path_buf(), lang, open.doc.text(), ver)
                };
                if sent {
                    self.ext_open_docs.insert(path.to_path_buf(), version);
                }
            }
        }
        // The active editor snapshot only needs to be pushed when the active
        // path changes (or on first sync). Edits already update the host's
        // copy through didChange above, and the host fires active-editor
        // changes itself when that document is active.
        let active_info = self.active.and_then(|idx| {
            let open = self.docs.get(idx)?;
            let path = open.doc.path.as_deref()?;
            Some((path, open))
        });
        match active_info {
            Some((path, open)) => {
                let path_changed = self.ext_active.as_deref() != Some(path);
                let selection = Self::ext_selection_of(&open.doc);
                if path_changed || self.ext_active_selection != Some(selection) {
                    let lang = open
                        .doc
                        .language
                        .lsp_id()
                        .unwrap_or("plaintext")
                        .to_string();
                    let version = open.doc.version as i64;
                    let owned_path = path.to_path_buf();
                    if host.set_active_editor(Some(
                        ActiveEditorSnapshot::new(owned_path.clone(), lang, "")
                            .with_version(version)
                            .with_selection(selection),
                    )) {
                        self.ext_active = Some(owned_path);
                        self.ext_active_selection = Some(selection);
                    }
                }
            }
            None => {
                if self.ext_active.is_some() && host.set_active_editor(None) {
                    self.ext_active = None;
                    self.ext_active_selection = None;
                }
            }
        }
        self.sync_exthost_debug();
    }

    pub(super) fn ext_position_of(doc: &TextDocument, pos: Position) -> ExtPosition {
        let line_idx = pos.line.min(doc.line_count().saturating_sub(1));
        let line = doc.line(line_idx);
        let col = pos.col.min(line.chars().count());
        ExtPosition::new(line_idx as u32, utf16_col(&line, col))
    }

    pub(super) fn ext_selection_of(doc: &TextDocument) -> ExtSelection {
        let selection = doc.selection;
        ExtSelection::new(
            Self::ext_position_of(doc, selection.anchor),
            Self::ext_position_of(doc, selection.cursor),
        )
    }

    pub(super) fn doc_position_from_ext(doc: &TextDocument, pos: ExtPosition) -> Position {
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
        let key = canonical_path_key(path);
        self.docs.iter().position(|o| {
            o.doc
                .path
                .as_ref()
                .is_some_and(|p| canonical_path_key(p) == key)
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
        // Idle frames with no debug session or breakpoints serialize the same
        // `null` / `[]` snapshot every frame; skip once that snapshot is
        // already recorded as sent.
        if !self.debug.is_active()
            && self.debug.breakpoints.is_empty()
            && self.debug.function_breakpoints.is_empty()
            && self
                .debug
                .exthost_session_sent
                .as_ref()
                .is_some_and(Value::is_null)
            && matches!(
                self.debug.exthost_breakpoints_sent.as_ref(),
                Some(Value::Array(items)) if items.is_empty()
            )
        {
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
        } else if self.debug.has_pending_start() {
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
            if bp.function_name.is_some() || bp.id.starts_with("function:") {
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
            if let Some(name) = Self::ext_function_breakpoint_name(bp) {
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
            self.record_pending_request(request_id);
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
        let ids: Vec<i64> = self.ext_inline_pending.keys().copied().collect();
        self.ext_inline_pending.clear();
        self.clear_pending_requests(ids);
        self.inline_auto_pending = false;
    }

    /// Detect any editor activity (typing, cursor movement, tab switch) since
    /// the last frame. A change dismisses the current ghost and schedules a
    /// fresh automatic inline completion request.
    pub(super) fn sync_inline_completion_activity(&mut self) {
        let open = self.active.and_then(|idx| self.docs.get(idx));
        let current_focus = self.focus == FocusArea::Editor;
        let current_path = open.and_then(|o| o.doc.path.as_deref());
        let current_version = open.map(|o| o.doc.version);
        let current_cursor = open.map(|o| o.doc.cursor());
        let current_selection = open.and_then(|o| o.doc.selected_range());
        let unchanged = self.inline_activity.as_ref().is_some_and(|prev| {
            prev.active == self.active
                && prev.editor_focus == current_focus
                && prev.path.as_deref() == current_path
                && prev.version == current_version
                && prev.cursor == current_cursor
                && prev.selection == current_selection
        });
        if unchanged {
            return;
        }
        let snapshot = InlineActivitySnapshot {
            active: self.active,
            editor_focus: current_focus,
            path: current_path.map(Path::to_path_buf),
            version: current_version,
            cursor: current_cursor,
            selection: current_selection,
        };
        let was_initial = self.inline_activity.is_none();
        let editor_focus = snapshot.editor_focus;
        let has_path = snapshot.path.is_some();
        self.inline_activity = Some(snapshot);
        if !was_initial
            || self.inline_completion.is_some()
            || !self.ext_inline_pending.is_empty()
        {
            self.invalidate_inline_completion();
        }
        if !was_initial && editor_focus && has_path {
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
            self.record_pending_request(request_id);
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
        self.docs[idx].clear_cursor_history();
        self.docs[idx].refresh_max_line_cols();
        self.inline_generation = self.inline_generation.wrapping_add(1);
        self.inline_completion = None;
        let pending_ids: Vec<i64> = self.ext_inline_pending.keys().copied().collect();
        self.ext_inline_pending.clear();
        self.clear_pending_requests(pending_ids);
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
            let status = format!("Running extension command: {command}");
            self.status_message = Some(status.clone());
            self.ext_command_status = Some((request_id, status));
        } else {
            self.status_message = Some("Extension host is not running".into());
        }
        cx.notify();
    }

    /// Clear the transient extension-command status only when it still
    /// belongs to this finished request, so later UI statuses are not lost.
    fn clear_ext_command_status(&mut self, request_id: i64) {
        let Some((pending_id, text)) = self.ext_command_status.as_ref() else {
            return;
        };
        if *pending_id != request_id {
            return;
        }
        if self.status_message.as_deref() == Some(text.as_str()) {
            self.status_message = None;
        }
        self.ext_command_status = None;
    }

    fn ext_position_to_doc(
        doc: &TextDocument,
        pos: &ExtPosition,
    ) -> Result<Position, String> {
        let line = pos.line as usize;
        if line >= doc.line_count() {
            return Err(format!(
                "position line {line} is out of range (document has {} lines)",
                doc.line_count()
            ));
        }
        let line_text = doc.line(line);
        let target = pos.character;
        let mut units = 0u32;
        let mut chars = 0usize;
        for ch in line_text.chars() {
            if units == target {
                return Ok(Position::new(line, chars));
            }
            let next = units + ch.len_utf16() as u32;
            if target < next {
                return Err(format!(
                    "position character {target} splits a UTF-16 surrogate pair on line {line}"
                ));
            }
            units = next;
            chars += 1;
        }
        if units == target {
            Ok(Position::new(line, chars))
        } else {
            Err(format!(
                "position character {target} is out of range on line {line}"
            ))
        }
    }

    fn ext_range_to_doc(
        doc: &TextDocument,
        start: &ExtPosition,
        end: &ExtPosition,
    ) -> Result<(Position, Position), String> {
        let start_pos = Self::ext_position_to_doc(doc, start)?;
        let end_pos = Self::ext_position_to_doc(doc, end)?;
        if start_pos > end_pos {
            return Err("edit range has start after end".to_string());
        }
        Ok((start_pos, end_pos))
    }

    fn convert_workspace_text_edits(
        doc: &TextDocument,
        edits: &[ExtWorkspaceTextEdit],
    ) -> Result<Vec<(Position, Position, String)>, String> {
        let mut converted: Vec<(Position, Position, String)> = Vec::with_capacity(edits.len());
        for edit in edits {
            let (start, end) = Self::ext_range_to_doc(doc, &edit.start, &edit.end)?;
            converted.push((start, end, edit.text.clone()));
        }
        converted.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        Ok(converted)
    }

    fn convert_ext_edits(
        doc: &TextDocument,
        edits: &[ExtEdit],
    ) -> Result<Vec<(Position, Position, String)>, String> {
        let mut converted: Vec<(Position, Position, String)> = Vec::with_capacity(edits.len());
        for edit in edits {
            let (start, end) = Self::ext_range_to_doc(doc, &edit.start, &edit.end)?;
            converted.push((start, end, edit.text.clone()));
        }
        converted.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        Ok(converted)
    }

    pub(super) fn close_open_docs_under_path(&mut self, path: &Path) {
        self.navigation.remove_path_under(path);
        let mut indices: Vec<usize> = self
            .docs
            .iter()
            .enumerate()
            .filter_map(|(idx, open)| {
                let doc_path = open.doc.path.as_ref()?;
                let key = canonical_path_key(doc_path);
                (key == path || key.starts_with(path)).then_some(idx)
            })
            .collect();
        indices.sort_unstable_by(|a, b| b.cmp(a));
        for idx in indices {
            self.close_tab_now(idx);
        }
    }

    pub(super) fn rename_open_docs_under_path(&mut self, old: &Path, new: &Path) {
        self.navigation.rename_path(old, new);
        let remaps: Vec<(usize, PathBuf, PathBuf)> = self
            .docs
            .iter()
            .enumerate()
            .filter_map(|(idx, open)| {
                let doc_path = open.doc.path.as_ref()?;
                let key = canonical_path_key(doc_path);
                if key == old {
                    Some((idx, doc_path.clone(), new.to_path_buf()))
                } else if let Some(rel) = key.strip_prefix(old).ok() {
                    Some((idx, doc_path.clone(), new.join(rel)))
                } else {
                    None
                }
            })
            .collect();
        // Keep old source paths in `ext_open_docs` so the next document sync
        // sends `didClose` for them. Drop the destination entry for any
        // document that lands there so the host re-opens it with its actual
        // content instead of skipping a same-version stale document.
        for (_, _, new_path) in &remaps {
            let key = canonical_path_key(new_path);
            self.ext_open_docs
                .retain(|path, _| canonical_path_key(path) != key);
        }
        for (idx, old_path, new_path) in remaps {
            let old_lang = self.docs[idx].doc.language;
            self.lsp_did_close(&old_path, old_lang);
            let new_lang = Language::from_path(&new_path);
            self.docs[idx].doc.path = Some(new_path);
            if new_lang != old_lang {
                self.docs[idx].doc.set_language(new_lang);
                self.docs[idx].minimap = None;
                self.docs[idx].fold_ranges.clear();
                self.docs[idx].folds.clear();
                self.docs[idx].fold_ranges_version = None;
                self.docs[idx].provider_fold_ranges.clear();
                self.docs[idx].provider_fold_ranges_version = None;
            }
            self.lsp_did_open(idx);
        }
    }

    /// Apply a chat edit card payload. Base versions captured when the card
    /// was received are verified first so a stale proposal cannot mutate an
    /// open document, a file op, or disk. The caller keeps failures local to
    /// the card instead of touching the global status message.
    #[cfg(test)]
    pub(super) fn apply_chat_edit_payload(
        &mut self,
        edits: &[ExtWorkspaceTextEdit],
        file_operations: &[ExtFileOperation],
        base_versions: &[(PathBuf, u64)],
    ) -> Result<(), String> {
        self.apply_chat_edit_payload_inner(edits, file_operations, base_versions, None)
    }

    /// Apply a chat edit card with the per-open-document identity snapshot
    /// captured when the part arrived, so closed-and-reopened documents are
    /// stale even when the new instance reuses the old version number.
    pub(super) fn apply_chat_edit_payload_with_snapshot(
        &mut self,
        edits: &[ExtWorkspaceTextEdit],
        file_operations: &[ExtFileOperation],
        base_versions: &[(PathBuf, u64)],
        base_instances: &[(PathBuf, u64)],
    ) -> Result<(), String> {
        self.apply_chat_edit_payload_inner(
            edits,
            file_operations,
            base_versions,
            Some(base_instances),
        )
    }

    fn apply_chat_edit_payload_inner(
        &mut self,
        edits: &[ExtWorkspaceTextEdit],
        file_operations: &[ExtFileOperation],
        base_versions: &[(PathBuf, u64)],
        base_instances: Option<&[(PathBuf, u64)]>,
    ) -> Result<(), String> {
        if edits.is_empty() && file_operations.is_empty() {
            return Err("chat edit has no changes".to_string());
        }
        let scope = ChatEditScope::from_payload(
            edits,
            file_operations,
            self.workspace.root.as_deref(),
        );
        for (key, expected_version) in base_versions {
            let open = self.docs.iter().find(|open| {
                open.doc
                    .path
                    .as_ref()
                    .is_some_and(|path| canonical_path_key(path) == *key)
            });
            let Some(open) = open else {
                return Err(format!(
                    "edit is stale: {} is no longer open",
                    key.display()
                ));
            };
            if open.doc.version != *expected_version {
                return Err(format!(
                    "edit is stale: {} changed since it was proposed",
                    key.display()
                ));
            }
            if let Some(instances) = base_instances {
                let Some((_, expected_instance)) =
                    instances.iter().find(|(path, _)| path == key)
                else {
                    return Err(format!(
                        "edit is stale: {} has no base snapshot",
                        key.display()
                    ));
                };
                if open.instance_id != *expected_instance {
                    return Err(format!(
                        "edit is stale: {} was closed and reopened since it was proposed",
                        key.display()
                    ));
                }
            }
        }
        // A document opened in the affected scope after the card was received
        // was absent from the snapshot and must invalidate the proposal too.
        for open in &self.docs {
            let Some(path) = open.doc.path.as_ref() else {
                continue;
            };
            let key = canonical_path_key(path);
            if !scope.contains(&key) {
                continue;
            }
            if !base_versions.iter().any(|(known, _)| known == &key) {
                return Err(format!(
                    "edit is stale: {} was opened after it was proposed",
                    key.display()
                ));
            }
        }
        self.apply_ext_workspace_edit(edits, file_operations)?;
        self.workspace.reload();
        Ok(())
    }

    fn apply_ext_workspace_edit(
        &mut self,
        edits: &[ExtWorkspaceTextEdit],
        file_operations: &[ExtFileOperation],
    ) -> Result<(), String> {
        let root = self
            .workspace
            .root
            .clone()
            .ok_or_else(|| "workspace edit requires an open folder".to_string())?;
        let root = root
            .canonicalize()
            .map_err(|e| format!("cannot resolve workspace root: {e}"))?;

        let mut resolved_ops: Vec<ResolvedFileOp> = Vec::with_capacity(file_operations.len());
        for op in file_operations {
            match op {
                ExtFileOperation::Create {
                    path,
                    overwrite,
                    ignore_if_exists,
                } => {
                    let path = resolve_workspace_edit_path(path, &root)?;
                    resolved_ops.push(ResolvedFileOp::Create {
                        path,
                        overwrite: *overwrite,
                        ignore_if_exists: *ignore_if_exists,
                    });
                }
                ExtFileOperation::Delete {
                    path,
                    recursive,
                    ignore_if_not_exists,
                } => {
                    let path = resolve_workspace_edit_path(path, &root)?;
                    resolved_ops.push(ResolvedFileOp::Delete {
                        path,
                        recursive: *recursive,
                        ignore_if_not_exists: *ignore_if_not_exists,
                    });
                }
                ExtFileOperation::Rename {
                    old_path,
                    new_path,
                    overwrite,
                    ignore_if_exists,
                } => {
                    let old_path = resolve_workspace_edit_path(old_path, &root)?;
                    let new_path = resolve_workspace_edit_path(new_path, &root)?;
                    resolved_ops.push(ResolvedFileOp::Rename {
                        old_path,
                        new_path,
                        overwrite: *overwrite,
                        ignore_if_exists: *ignore_if_exists,
                    });
                }
            }
        }

        // Preflight every file operation against an in-memory overlay.
        let mut vfs = VirtualFs::new(root.clone());
        let mut effects: Vec<FileOpEffect> = Vec::new();
        for op in &resolved_ops {
            match op {
                ResolvedFileOp::Create {
                    path,
                    overwrite,
                    ignore_if_exists,
                } => {
                    let outcome = vfs.create_file(path, *overwrite, *ignore_if_exists)?;
                    effects.push(FileOpEffect::Create {
                        path: path.clone(),
                        outcome,
                    });
                }
                ResolvedFileOp::Delete {
                    path,
                    recursive,
                    ignore_if_not_exists,
                } => {
                    let existed = vfs.delete_path(path, *recursive, *ignore_if_not_exists)?;
                    effects.push(FileOpEffect::Delete {
                        path: path.clone(),
                        existed,
                    });
                }
                ResolvedFileOp::Rename {
                    old_path,
                    new_path,
                    overwrite,
                    ignore_if_exists,
                } => {
                    let (renamed, replaced) =
                        vfs.rename_path(old_path, new_path, *overwrite, *ignore_if_exists)?;
                    if renamed {
                        effects.push(FileOpEffect::Rename {
                            old_path: old_path.clone(),
                            new_path: new_path.clone(),
                            replaced,
                        });
                    }
                }
            }
        }

        // Simulate how open documents' paths change after the file ops.
        let mut open_paths: Vec<Option<PathBuf>> = self
            .docs
            .iter()
            .map(|open| open.doc.path.as_ref().map(|path| canonical_path_key(path)))
            .collect();
        for effect in &effects {
            match effect {
                FileOpEffect::Delete {
                    path,
                    existed: true,
                } => {
                    for slot in open_paths.iter_mut() {
                        if slot
                            .as_ref()
                            .is_some_and(|p| p == path || p.starts_with(path))
                        {
                            *slot = None;
                        }
                    }
                }
                FileOpEffect::Rename {
                    old_path,
                    new_path,
                    replaced,
                } => {
                    if *replaced {
                        for slot in open_paths.iter_mut() {
                            if let Some(p) = slot.as_mut() {
                                if *p != *old_path
                                    && (*p == *new_path || p.starts_with(new_path))
                                {
                                    *slot = None;
                                }
                            }
                        }
                    }
                    for slot in open_paths.iter_mut() {
                        let Some(p) = slot.as_mut() else {
                            continue;
                        };
                        if *p == *old_path {
                            *p = new_path.clone();
                        } else if let Ok(rel) = p.strip_prefix(old_path).map(Path::to_path_buf) {
                            *p = new_path.join(rel);
                        }
                    }
                }
                _ => {}
            }
        }

        let mut groups: Vec<(PathBuf, Vec<ExtWorkspaceTextEdit>)> = Vec::new();
        for edit in edits {
            let path = resolve_workspace_edit_path(&edit.path, &root)?;
            // Text edits must target the path after the workspace's own file
            // operations (e.g. rename old -> new with an edit on old).
            let path = rebase_path_through_effects(&path, &effects).ok_or_else(|| {
                format!(
                    "workspace edit targets a path removed by file operations: {}",
                    path.display()
                )
            })?;
            if let Some((_, list)) = groups.iter_mut().find(|(existing, _)| existing == &path) {
                list.push(edit.clone());
            } else {
                groups.push((path, vec![edit.clone()]));
            }
        }

        // Preflight all text edits (UTF-8, range validation, application on a
        // clone for disk files and on the in-memory buffer for open docs).
        let mut planned_open: Vec<PlannedOpenEdits> = Vec::new();
        let mut planned_disk: Vec<PlannedDiskWrite> = Vec::new();
        for (path, list) in groups {
            let open_idx = open_paths
                .iter()
                .position(|slot| slot.as_deref() == Some(path.as_path()));
            if let Some(idx) = open_idx {
                let converted = Self::convert_workspace_text_edits(&self.docs[idx].doc, &list)?;
                planned_open.push(PlannedOpenEdits {
                    path,
                    edits: converted,
                });
                continue;
            }
            let bytes = vfs.read_file(&path)?;
            let text = String::from_utf8(bytes)
                .map_err(|_| format!("file is not valid UTF-8: {}", path.display()))?;
            let mut doc = TextDocument::from_text(Some(path.clone()), &text);
            let converted = Self::convert_workspace_text_edits(&doc, &list)?;
            for (start, end, replacement) in &converted {
                doc.apply_edit(*start, *end, replacement);
            }
            let content = doc.text();
            vfs.write_file(&path, content.as_bytes().to_vec());
            planned_disk.push(PlannedDiskWrite { path, content });
        }

        // All validation succeeded: commit filesystem operations.
        // Track committed ops so we can roll back on partial failure.
        let mut committed: Vec<CommittedFileOp> = Vec::new();
        for op in &resolved_ops {
            match commit_file_operation(op) {
                Ok(done) => committed.push(done),
                Err(e) => {
                    // Roll back committed operations in reverse order.
                    for prev in committed.iter().rev() {
                        if let Err(rollback_err) = prev.rollback() {
                            self.push_output(format!(
                                "workspace edit rollback failure: {rollback_err}"
                            ));
                        }
                    }
                    return Err(e);
                }
            }
        }
        for done in &committed {
            if let Err(e) = done.finish() {
                self.push_output(format!("workspace edit cleanup failure: {e}"));
            }
        }
        for effect in &effects {
            match effect {
                FileOpEffect::Create { path, outcome } => match outcome {
                    CreateOutcome::Created => {
                        emit_extension_fs_event(&self.exthost, "create", path);
                    }
                    CreateOutcome::Overwritten => {
                        emit_extension_fs_event(&self.exthost, "change", path);
                    }
                    CreateOutcome::Skipped => {}
                },
                FileOpEffect::Delete { path, existed } => {
                    if *existed {
                        emit_extension_fs_event(&self.exthost, "delete", path);
                        self.close_open_docs_under_path(path);
                    }
                }
                FileOpEffect::Rename {
                    old_path,
                    new_path,
                    replaced,
                } => {
                    if *replaced {
                        emit_extension_fs_event(&self.exthost, "delete", new_path);
                        self.close_open_docs_under_path(new_path);
                    }
                    emit_extension_fs_event(&self.exthost, "delete", old_path);
                    self.rename_open_docs_under_path(old_path, new_path);
                    emit_extension_fs_event(&self.exthost, "create", new_path);
                }
            }
        }

        let mut apply_result: Result<(), String> = Ok(());
        for plan in planned_open {
            let Some(idx) = self.ext_doc_index(&plan.path) else {
                apply_result = Err(format!(
                    "document closed during workspace edit: {}",
                    plan.path.display()
                ));
                break;
            };
            let undo_marker = self.docs[idx].doc.undo_revision_marker();
            let selection_before = self.docs[idx].doc.selection;
            for (start, end, replacement) in plan.edits {
                self.docs[idx].doc.apply_edit(start, end, &replacement);
            }
            // One workspace/chat edit is one undo step per open document.
            self.docs[idx]
                .doc
                .merge_undo_since(undo_marker, selection_before);
            self.docs[idx].clear_cursor_history();
            self.docs[idx].refresh_max_line_cols();
        }
        if apply_result.is_ok() {
            for write in planned_disk {
                if let Some(parent) = write.path.parent() {
                    if let Err(e) = std::fs::create_dir_all(parent) {
                        apply_result = Err(format!(
                            "failed to create {}: {e}",
                            parent.display()
                        ));
                        break;
                    }
                }
                if let Err(e) = std::fs::write(&write.path, write.content.as_bytes()) {
                    apply_result = Err(format!(
                        "failed to write {}: {e}",
                        write.path.display()
                    ));
                    break;
                }
                emit_extension_fs_event(&self.exthost, "change", &write.path);
            }
        }
        // File operations and document renames already committed by this
        // point; always push whatever state exists to servers/host even if a
        // later edit or disk write failed.
        self.lsp_sync_changes();
        self.sync_exthost_documents();
        apply_result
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
        let converted = match Self::convert_ext_edits(&self.docs[idx].doc, edits) {
            Ok(converted) => converted,
            Err(_) => return false,
        };
        for (start, end, text) in converted {
            self.docs[idx].doc.apply_edit(start, end, &text);
        }
        self.docs[idx].clear_cursor_history();
        self.docs[idx].refresh_max_line_cols();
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
        let result = self.docs[idx]
            .doc
            .insert_snippet(snippet, file_path.as_deref());
        self.docs[idx].refresh_max_line_cols();
        result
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
            self.record_pending_request(request_id);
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
            self.record_pending_request(request_id);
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
        if self.ext_marketplace_scheduler.is_none() {
            match MarketplaceSearchScheduler::spawn(cx.ui_sender(), cx.weak_entity()) {
                Ok(scheduler) => self.ext_marketplace_scheduler = Some(scheduler),
                Err(error) => {
                    self.ext_marketplace_loading = false;
                    self.ext_marketplace_results.clear();
                    self.ext_marketplace_error = Some(error);
                    cx.notify();
                    return;
                }
            }
        }
        let job = MarketplaceSearchJob {
            base: self.marketplace_base_url.clone(),
            query,
            generation,
        };
        let scheduled = self
            .ext_marketplace_scheduler
            .as_ref()
            .is_some_and(|scheduler| scheduler.schedule(job));
        if !scheduled {
            if let Some(mut scheduler) = self.ext_marketplace_scheduler.take() {
                scheduler.shutdown();
            }
            self.ext_marketplace_loading = false;
            self.ext_marketplace_results.clear();
            self.ext_marketplace_error = Some("Marketplace search worker stopped".to_string());
        }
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
        let extensions_dir = self.extensions_root();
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
        let pending_key = key.clone();
        let spawned = std::thread::Builder::new()
            .name("bucode-vsix-install".into())
            .spawn(move || {
                let result = marketplace::download_vsix(&url, &tmp)
                    .and_then(|_| vsix::install_vsix(&tmp, &extensions_dir));
                let _ = std::fs::remove_file(&tmp);
                let _ = sender.send(move |app| {
                    weak.update(app, |wb, cx| {
                        wb.on_marketplace_install_finished(&display_id, &pending_key, result, cx);
                        cx.notify();
                    });
                });
            });
        if let Err(error) = spawned {
            self.ext_pending_installs.remove(&key);
            let message = format!("cannot start install worker: {error}");
            self.status_message = Some(format!("Install failed for {id}: {message}"));
            self.push_output(format!("[extension] install failed for {id}: {message}"));
        }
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
        let extensions_dir = self.extensions_root();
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
        let config_root = self.extensions_root();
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

    fn extension_named_icon(&self, extension: Option<&str>, icon: &str) -> Option<Div> {
        icons::extension_named_icon(&self.ext_custom_icons, extension, icon)
    }

    /// Render a container/view icon from its validated named icon or image
    /// path. Callers wrap the result in their surface-specific sizing box.
    pub(super) fn extension_icon_el(
        &self,
        icon: Option<&Path>,
        icon_name: Option<&str>,
        extension: Option<&str>,
        mask_class: &'static str,
    ) -> Option<Div> {
        if let Some(name) = icon_name {
            if let Some(el) = self.extension_named_icon(extension, name) {
                return Some(el);
            }
        }
        icon.and_then(icons::readable_mask_path)
            .and_then(|path| icons::mask_icon(&path, mask_class))
    }

    fn ext_command_icon_el(&self, extension: Option<&str>, icon: &str) -> Option<Div> {
        let trimmed = icon.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.starts_with("$(") || trimmed.starts_with("codicon-") {
            let glyph = self
                .extension_named_icon(extension, trimmed)
                .unwrap_or_else(|| icons::icon(icons::SETTINGS_GEAR));
            return Some(div().class("ext-view-action-icon").child(glyph));
        }
        if let Some(path) = icons::readable_mask_path(Path::new(trimmed)) {
            if let Some(masked) = icons::mask_icon(&path, "ext-action-mask") {
                return Some(div().class("ext-view-action-icon").child(masked));
            }
        }
        self.extension_named_icon(extension, trimmed)
            .map(|glyph| div().class("ext-view-action-icon").child(glyph))
    }

    fn render_ext_tree_nodes(
        &self,
        view_id: &str,
        extension: Option<&str>,
        custom_icons: &icons::CustomIconMap,
        nodes: &[super::ExtTreeItemNode],
        depth: usize,
        state: &super::ExtTreeViewState,
        ancestors: &mut Vec<String>,
        rows_left: &mut usize,
        inline_cache: &mut TreeInlineMenuCache<'_>,
        cx: &mut Context<Self>,
    ) -> Vec<Div> {
        let mut rows = Vec::new();
        if depth > MAX_EXT_TREE_DEPTH {
            return rows;
        }
        for node in nodes {
            if *rows_left == 0 {
                break;
            }
            if ancestors.contains(&node.key) {
                continue;
            }
            *rows_left = rows_left.saturating_sub(1);
            let expanded = node.is_collapsible() && state.expanded.contains(&node.key);
            let pad = 8.0 + depth as f32 * 12.0;
            let mut row = div()
                .id(format!("ext-tree-item-{}-{}", view_id, node.handle))
                .class("tree-row ext-tree-row")
                .pl(px(pad));
            if node.is_collapsible() {
                let chev = if expanded {
                    icons::CHEVRON_DOWN
                } else {
                    icons::CHEVRON_RIGHT
                };
                row = row.child(div().class("chevron").child(icons::icon(chev)));
            } else {
                row = row.child(div().class("chevron"));
            }
            if let Some(icon) = &node.icon {
                if node.icon_path_ok {
                    row = row.child(
                        div()
                            .class("icon ext-tree-icon")
                            .child(img().src(icon.clone())),
                    );
                } else if let Some(named) =
                    icons::extension_named_icon(custom_icons, extension, icon)
                {
                    row = row.child(div().class("icon ext-tree-icon").child(named));
                } else {
                    row = row.child(
                        div()
                            .class("ext-tree-icon-fallback")
                            .child(icons::icon(icons::CIRCLE_OUTLINE)),
                    );
                }
            } else {
                row = row.child(
                    div()
                        .class("ext-tree-icon-fallback")
                        .child(icons::icon(icons::CIRCLE_OUTLINE)),
                );
            }
            row = row.child(span().class("tree-label").child(node.label.clone()));
            if let Some(desc) = &node.description {
                row = row.child(span().class("ext-tree-desc").child(desc.clone()));
            }
            let inline_actions =
                self.render_tree_row_inline_actions(view_id, node, inline_cache, cx);
            if !inline_actions.is_empty() {
                let mut actions = div().class("ext-tree-actions");
                for action in inline_actions {
                    actions = actions.child(action);
                }
                row = row.child(actions);
            }
            if let Some(tooltip) = &node.tooltip {
                row = row.title(tooltip.clone());
            }
            let view_id_owned = view_id.to_string();
            let click_view = view_id.to_string();
            let handle = node.handle.clone();
            let key = node.key.clone();
            let collapsible = node.is_collapsible();
            let command = node.command.clone();
            row = row.on_click(cx.listener(move |this, _, _, cx| {
                this.focused_view = Some(click_view.clone());
                this.focus = FocusArea::Explorer;
                if let Some((cmd, args)) = command.clone() {
                    cx.stop_propagation();
                    this.run_extension_command_with_args(&cmd, args, cx);
                } else if collapsible {
                    cx.stop_propagation();
                    this.toggle_ext_tree_node(&view_id_owned, &key, &handle, cx);
                }
            }));
            let ctx_view = view_id.to_string();
            let ctx_handle = node.handle.clone();
            let ctx_value = node.context_value.clone();
            let ctx_resource = node.resource_uri.clone();
            row = row.on_context_menu(cx.listener(
                move |this, e: &ContextMenuEvent, _, cx| {
                    cx.stop_propagation();
                    this.focus = FocusArea::Explorer;
                    this.focused_view = Some(ctx_view.clone());
                    this.context_menu = Some(super::ContextMenuState {
                        x: e.position.x.0,
                        y: e.position.y.0,
                        target: ContextMenuTarget::ExtTreeItem {
                            view_id: ctx_view.clone(),
                            handle: ctx_handle.clone(),
                            context_value: ctx_value.clone(),
                            resource_uri: ctx_resource.clone(),
                        },
                        submenus: Vec::new(),
                    });
                    cx.notify();
                },
            ));
            rows.push(row);
            if expanded {
                if let Some(children) = state.children.get(&node.key) {
                    ancestors.push(node.key.clone());
                    rows.extend(self.render_ext_tree_nodes(
                        view_id,
                        extension,
                        custom_icons,
                        children,
                        depth + 1,
                        state,
                        ancestors,
                        rows_left,
                        inline_cache,
                        cx,
                    ));
                    ancestors.pop();
                } else if state.pending.contains(&node.key) {
                    if *rows_left > 0 {
                        *rows_left -= 1;
                        rows.push(
                            div()
                                .class("ext-tree-loading")
                                .pl(px(24.0 + depth as f32 * 12.0))
                                .child("Loading…"),
                        );
                    }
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
        let mut container = div()
            .id(format!("ext-tree-{view_id}"))
            .class("ext-tree");
        let Some(state) = self.ext_tree.get(view_id) else {
            return container.child(
                div()
                    .class("ext-tree-empty")
                    .child("Loading…"),
            );
        };
        let error = state.error.clone();
        let has_roots = !state.roots.is_empty();
        let requested = state.requested;
        if !has_roots {
            if let Some(error) = error {
                return container.child(div().class("ext-tree-empty").child(error));
            }
            if requested {
                if let Some(welcome) = self.render_ext_welcome(view_id, cx) {
                    return container.child(welcome);
                }
                return container.child(div().class("ext-tree-empty").child("No items"));
            }
            return container
                .child(div().class("ext-tree-empty").child("Loading…"));
        }
        if let Some(error) = error {
            return container.child(div().class("ext-tree-empty").child(error));
        }
        let Some(state) = self.ext_tree.get(view_id) else {
            return container;
        };
        let extension = self
            .ext_views
            .iter()
            .find(|view| view.id == view_id)
            .and_then(|view| view.extension.clone());
        let mut ancestors = Vec::new();
        let mut rows_left = MAX_EXT_TREE_ROWS;
        let mut inline_cache = self.tree_inline_menu_cache();
        let rows = self.render_ext_tree_nodes(
            view_id,
            extension.as_deref(),
            &self.ext_custom_icons,
            &state.roots,
            0,
            state,
            &mut ancestors,
            &mut rows_left,
            &mut inline_cache,
            cx,
        );
        for row in rows {
            container = container.child(row);
        }
        container
    }

    pub(super) fn render_ext_welcome(
        &mut self,
        view_id: &str,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let contents = self.welcome_content_blocks(view_id);
        if contents.is_empty() {
            return None;
        }
        let mut wrap = div()
            .id(format!("ext-welcome-{view_id}"))
            .class("ext-welcome");
        let mut lines_rendered = 0usize;
        'outer: for (ext_id, block) in contents {
            for raw_line in block.lines() {
                if lines_rendered >= 64 {
                    break 'outer;
                }
                let line = raw_line.trim();
                if line.is_empty() {
                    continue;
                }
                let line_index = lines_rendered;
                lines_rendered += 1;
                let mut row = div().class("ext-welcome-line");
                for (segment_index, segment) in
                    parse_welcome_line(line).into_iter().enumerate()
                {
                    match segment {
                        WelcomeSegment::Text(text) => {
                            row = row.child(span().class("ext-welcome-text").child(text));
                        }
                        WelcomeSegment::Icon(name) => {
                            if let Some(icon) = icons::extension_named_icon(
                                &self.ext_custom_icons,
                                Some(ext_id.as_str()),
                                &name,
                            ) {
                                row = row.child(icon.class("ext-welcome-icon"));
                            } else {
                                row = row.child(
                                    span()
                                        .class("codicon ext-welcome-icon")
                                        .child(""),
                                );
                            }
                        }
                        WelcomeSegment::Command(label, command) => {
                            let cmd = command.clone();
                            row = row.child(
                                div()
                                    .id(format!(
                                        "ext-welcome-link-{view_id}-{line_index}-{segment_index}"
                                    ))
                                    .class("ext-welcome-link")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.queue_view_command(&cmd, cx);
                                    }))
                                    .child(label),
                            );
                        }
                        WelcomeSegment::Url(label, url) => {
                            let target = url.clone();
                            row = row.child(
                                div()
                                    .id(format!(
                                        "ext-welcome-link-{view_id}-{line_index}-{segment_index}"
                                    ))
                                    .class("ext-welcome-link")
                                    .title(url)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        if let Err(err) = open_external_uri(&target) {
                                            this.status_message =
                                                Some(format!("Cannot open link: {err}"));
                                            cx.notify();
                                        }
                                    }))
                                    .child(label),
                            );
                        }
                    }
                }
                wrap = wrap.child(row);
            }
        }
        Some(wrap)
    }

    /// Visible `viewsWelcome` blocks for a rendered view surface, in
    /// contribution order. Targets resolve through VS Code's
    /// `ViewIdentifierMap` aliases. Surfaces bucode does not render (the
    /// Testing view and built-in `remote`/`test` container views) are skipped
    /// here rather than dropped from extension manifests.
    fn welcome_content_blocks(&self, view_id: &str) -> Vec<(String, String)> {
        if !self.welcome_view_rendered(view_id) {
            return Vec::new();
        }
        let mut ctx = self.key_context();
        ctx.extra
            .insert("view".to_string(), serde_json::json!(view_id));
        let mut contents: Vec<(String, String)> = Vec::new();
        for ext in self.extensions.iter().filter(|ext| extension_is_available(ext)) {
            for welcome in &ext.view_welcomes {
                if canonical_welcome_view_id(&welcome.view) != view_id {
                    continue;
                }
                let when = welcome.when.as_deref().map(str::trim).unwrap_or("");
                if !when.is_empty() && !ctx.eval(when) {
                    continue;
                }
                if !welcome.contents.trim().is_empty() {
                    contents.push((ext.id.clone(), welcome.contents.clone()));
                }
            }
        }
        contents
    }

    /// Whether this workbench draws a welcome surface for the canonical view
    /// ID. The built-in debug, explorer empty view, and SCM views render;
    /// Testing has no view, and contributed views in the built-in
    /// `remote`/`test` containers are never rendered.
    fn welcome_view_rendered(&self, view_id: &str) -> bool {
        match view_id {
            "workbench.debug.welcome"
            | "workbench.explorer.emptyView"
            | "workbench.scm" => true,
            "workbench.view.testing" => false,
            _ => self
                .ext_views
                .iter()
                .find(|view| view.id == view_id)
                .is_some_and(|view| match view.container.as_str() {
                    "remote" | "test" => false,
                    "explorer" | "scm" | "debug" => true,
                    container => self
                        .ext_view_containers
                        .iter()
                        .any(|candidate| candidate.id == container),
                }),
        }
    }

    /// Initial collapsed state for a contributed view. VS Code collapses all
    /// views contributed to the built-in explorer, scm, and debug containers
    /// regardless of their manifest `visibility`.
    fn ext_view_initial_collapsed(view: &ViewContribution) -> bool {
        matches!(view.container.as_str(), "explorer" | "scm" | "debug")
            || view.visibility.as_deref() == Some("collapsed")
    }

    fn toggle_ext_view_collapsed(&mut self, view_id: &str, cx: &mut Context<Self>) {
        let default_collapsed = self
            .ext_views
            .iter()
            .find(|view| view.id == view_id)
            .is_some_and(Self::ext_view_initial_collapsed);
        let collapsed = self
            .ext_view_collapsed
            .get(view_id)
            .copied()
            .unwrap_or(default_collapsed);
        self.ext_view_collapsed
            .insert(view_id.to_string(), !collapsed);
        cx.notify();
    }

    fn render_ext_view_section(
        &mut self,
        view_id: &str,
        view_name: String,
        icon: Option<PathBuf>,
        icon_name: Option<String>,
        extension: Option<String>,
        is_webview: bool,
        collapsed: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut ctx = self.key_context();
        ctx.extra
            .insert("view".to_string(), serde_json::json!(view_id));
        let all_nodes = self.build_menu_nodes("view/title", &ctx, 0);
        let mut inline_nodes = Vec::new();
        let mut overflow_nodes = Vec::new();
        for node in all_nodes {
            let base = context_group_parts(&node.group).0;
            if base == "navigation" || base == "inline" {
                inline_nodes.push(node);
            } else {
                overflow_nodes.push(node);
            }
        }
        let mut title_row = div().class("ext-view-title");
        if let Some(icon_el) = self.extension_icon_el(
            icon.as_deref(),
            icon_name.as_deref(),
            extension.as_deref(),
            "ext-view-mask",
        ) {
            title_row = title_row.child(div().class("ext-view-title-icon").child(icon_el));
        }
        title_row = title_row.child(span().class("ext-view-title-label").child(view_name));
        let toggle_view = view_id.to_string();
        let chevron = if collapsed {
            icons::CHEVRON_RIGHT
        } else {
            icons::CHEVRON_DOWN
        };
        let mut header = div()
            .id(format!("ext-view-header-{view_id}"))
            .class("section-header ext-view-header")
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_ext_view_collapsed(&toggle_view, cx);
            }))
            .child(div().class("chevron").child(icons::icon(chevron)))
            .child(title_row);
        if !inline_nodes.is_empty() || !overflow_nodes.is_empty() {
            let mut action_row = div().class("ext-view-actions");
            for node in inline_nodes {
                let key = node.id_key.clone();
                let display_label = node.display_label(true);
                let tooltip = node
                    .alt_tooltip(true)
                    .unwrap_or_else(|| display_label.to_string());
                let icon_el = node
                    .icon
                    .as_deref()
                    .and_then(|icon| self.ext_command_icon_el(node.extension.as_deref(), icon));
                let has_icon = icon_el.is_some();
                let class = match (has_icon, node.enabled) {
                    (true, true) => "ext-view-action".to_string(),
                    (true, false) => "ext-view-action action-disabled".to_string(),
                    (false, true) => "ext-view-action ext-view-action-labeled".to_string(),
                    (false, false) => {
                        "ext-view-action ext-view-action-labeled action-disabled".to_string()
                    }
                };
                let mut btn = div()
                    .id(format!("ext-view-action-{view_id}-{key}"))
                    .class(class)
                    .title(tooltip);
                if let Some(submenu_id) = node.submenu.clone() {
                    let open_view = view_id.to_string();
                    btn = btn.on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.ext_view_menu = Some(ExtViewMenuState {
                                view_id: open_view.clone(),
                                x: e.position.x.0 - 200.0,
                                y: e.position.y.0 + 4.0,
                                root_submenu: Some(submenu_id.clone()),
                                submenus: Vec::new(),
                            });
                            cx.notify();
                        }),
                    );
                } else if node.enabled {
                    let cmd_click = node.command.clone();
                    let alt_click = node.alt.clone();
                    btn = btn.on_click(cx.listener(
                        move |this, e: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            let use_alt = alt_click
                                .as_ref()
                                .is_some_and(|alt| alt.enabled)
                                && alt_modifier_active(e.up.modifiers);
                            let command = match (&alt_click, use_alt) {
                                (Some(alt), true) => alt.command.as_str(),
                                _ => cmd_click.as_str(),
                            };
                            this.queue_view_command(command, cx);
                        },
                    ));
                }
                if let Some(icon) = icon_el {
                    btn = btn.child(icon);
                } else {
                    let short: String = display_label.chars().take(24).collect();
                    btn = btn
                        .child(span().class("ext-view-action-label").child(short));
                }
                action_row = action_row.child(btn);
            }
            if !overflow_nodes.is_empty() {
                let open_view = view_id.to_string();
                let more = div()
                    .id(format!("ext-view-more-{view_id}"))
                    .class("ext-view-action ext-view-more")
                    .title("More Actions…")
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.ext_view_menu = Some(ExtViewMenuState {
                                view_id: open_view.clone(),
                                x: e.position.x.0 - 200.0,
                                y: e.position.y.0 + 4.0,
                                root_submenu: None,
                                submenus: Vec::new(),
                            });
                            cx.notify();
                        }),
                    )
                    .child(icons::icon(icons::ELLIPSIS));
                action_row = action_row.child(more);
            }
            header = header.child(action_row);
        }
        let mut section = div()
            .id(format!("ext-view-{view_id}"))
            .class(if collapsed {
                "ext-view-section collapsed"
            } else {
                "ext-view-section"
            })
            .child(header);
        if !collapsed {
            let body = if is_webview {
                self.ensure_ext_webview_view(view_id);
                self.render_webview_view(view_id, cx)
            } else {
                self.render_ext_tree_view(view_id, cx)
            };
            section = section.child(body);
        }
        section
    }

    pub(crate) fn render_ext_container_views(
        &mut self,
        container_id: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut wrap = div().class("ext-container-views");
        for idx in 0..self.ext_views.len() {
            let view = &self.ext_views[idx];
            if !matches!(view.kind.as_str(), "tree" | "webview")
                || view.container != container_id
            {
                continue;
            }
            let collapsed = self
                .ext_view_collapsed
                .get(&view.id)
                .copied()
                .unwrap_or_else(|| Self::ext_view_initial_collapsed(view));
            let view_id = view.id.clone();
            let view_name = view.name.clone();
            let icon = view.icon.clone();
            let icon_name = view.icon_name.clone();
            let extension = view.extension.clone();
            let is_webview = view.kind == "webview";
            wrap = wrap.child(self.render_ext_view_section(
                &view_id,
                view_name,
                icon,
                icon_name,
                extension,
                is_webview,
                collapsed,
                cx,
            ));
        }
        wrap
    }

    pub(crate) fn render_ext_explorer_views(&mut self, cx: &mut Context<Self>) -> Div {
        div()
            .class("ext-explorer-views")
            .child(self.render_ext_container_views("explorer", cx))
    }

    pub(crate) fn render_ext_custom_sidebar_body(&mut self, cx: &mut Context<Self>) -> Div {
        let container = self.ext_sidebar_container.clone();
        let body = div()
            .id(format!("ext-container-{container}"))
            .class("sidebar-body ext-container-body");
        let has_view = self
            .ext_views
            .iter()
            .any(|view| matches!(view.kind.as_str(), "tree" | "webview") && view.container == container);
        if !has_view {
            if self.exthost.is_some() && !self.exthost_ready {
                return body.child(render_ext_loading_panel(
                    "ext-container-loading",
                    "Loading extension views…",
                    "Waiting for the extension host to register contributed views.",
                    4,
                ));
            }
            return body.child(render_ext_empty_state(
                "ext-container-empty",
                icons::EXTENSIONS,
                "No views contributed",
                "This extension container does not contribute any views yet.",
                None,
            ));
        }
        body.child(self.render_ext_container_views(&container, cx))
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
                    .child(icons::icon(icons::DESKTOP_DOWNLOAD))
                    .child(span().child("Install from VSIX...")),
            ),
        );

        let host_loading = self.exthost.is_some() && !self.exthost_ready;
        if self.exthost.is_none() {
            body = body.child(render_ext_empty_state(
                "ext-host-stopped",
                icons::EXTENSIONS,
                "No extensions loaded",
                "No extension host is running for this folder.",
                Some(format!(
                    "Install a VSIX or add VS Code-style extensions under {} or <folder>/.bucode/extensions.",
                    self.extensions_root().display()
                )),
            ));
        } else if host_loading && query.trim().is_empty() {
            body = body.child(
                div()
                    .id("ext-installed-header")
                    .class("section-header")
                    .child("INSTALLED · LOADING"),
            );
            body = body.child(render_ext_loading_panel(
                "extensions-loading",
                "Loading extensions…",
                "Discovering installed extensions and starting the extension host.",
                6,
            ));
        } else if self.extensions.is_empty() && query.trim().is_empty() {
            body = body.child(render_ext_empty_state(
                "ext-installed-empty",
                icons::EXTENSIONS,
                "No extensions installed",
                "Extensions you install will appear here.",
                Some(format!(
                    "Use Install from VSIX… above or add extensions under {}.",
                    self.extensions_root().display()
                )),
            ));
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
            let config_root = self.extensions_root();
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
                            .child(icons::icon(icons::GEAR)),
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
                        .class("ext-market-state ext-market-loading-state")
                        .child("Searching Open VSX…")
                        .child(render_ext_skeleton_rows(3)),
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

    fn queue_view_command(&mut self, command: &str, cx: &mut Context<Self>) {
        let Some(parsed) = parse_view_command(command) else {
            return;
        };
        self.pending_view_command = Some(parsed);
        cx.notify();
    }

    /// Custom editor contributions matching `path`, in extension registration
    /// order, with VS Code priority rank and provider display name resolved.
    fn matching_custom_editors(&self, path: &Path) -> Vec<MatchedCustomEditor> {
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if file_name.is_empty() {
            return Vec::new();
        }
        let language = Language::from_path(path)
            .lsp_id()
            .unwrap_or("plaintext")
            .to_string();
        let mut seen: HashSet<String> = HashSet::new();
        let mut matches = Vec::new();
        for ext in self
            .extensions
            .iter()
            .filter(|ext| extension_is_available(ext))
        {
            let provider = extension_provider_name(ext);
            for editor in &ext.custom_editors {
                let view_type = editor.view_type.trim();
                if view_type.is_empty() {
                    continue;
                }
                // VS Code's ContributedCustomEditors map keeps the first
                // registration for each viewType even when that contribution's
                // selector does not match the resource.
                if !seen.insert(view_type.to_string()) {
                    continue;
                }
                let specificity = editor
                    .selectors
                    .iter()
                    .filter_map(|selector| {
                        custom_selector_match_specificity(selector, path, &file_name, &language)
                    })
                    .max();
                if let Some(specificity) = specificity {
                    matches.push(MatchedCustomEditor {
                        rank: custom_editor_priority_rank(editor.priority.as_deref()),
                        specificity,
                        provider: provider.clone(),
                        editor: editor.clone(),
                    });
                }
            }
        }
        matches
    }

    pub(super) fn custom_editor_for_path(&self, path: &Path) -> Option<CustomEditorContribution> {
        let mut best: Option<MatchedCustomEditor> = None;
        for matched in self.matching_custom_editors(path) {
            if matched.rank < 3 {
                continue;
            }
            // VS Code sorts equal-priority registrations by longest matching
            // glob pattern first, then preserves registration order.
            if best.as_ref().is_none_or(|current| {
                (matched.rank, matched.specificity)
                    > (current.rank, current.specificity)
            }) {
                best = Some(matched);
            }
        }
        best.map(|matched| matched.editor)
    }

    /// View type of the editor chosen for `path` when no explicit editor is
    /// requested: the highest-rank matching default custom editor, otherwise
    /// the built-in text editor id `"default"`.
    fn default_editor_id_from_matches(matches: &[MatchedCustomEditor]) -> String {
        let mut best: Option<&MatchedCustomEditor> = None;
        for matched in matches {
            if matched.rank < 3 {
                continue;
            }
            if best.is_none_or(|current| {
                (matched.rank, matched.specificity)
                    > (current.rank, current.specificity)
            }) {
                best = Some(matched);
            }
        }
        best.map(|matched| matched.editor.view_type.trim().to_string())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| TEXT_EDITOR_VIEW_TYPE.to_string())
    }

    /// Comma-separated editor view types available for `path`, ordered by
    /// VS Code priority rank (default custom editors, text editor, option,
    /// explicit) with stable registration order ties.
    pub(super) fn available_editor_ids_for_path(&self, path: &Path) -> String {
        let mut entries: Vec<(u8, usize, String)> = self
            .matching_custom_editors(path)
            .into_iter()
            .filter_map(|matched| {
                let id = matched.editor.view_type.trim().to_string();
                (!id.is_empty() && id != TEXT_EDITOR_VIEW_TYPE)
                    .then_some((matched.rank, matched.specificity, id))
            })
            .collect();
        entries.push((3, 1, TEXT_EDITOR_VIEW_TYPE.to_string()));
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let mut ids: Vec<String> = Vec::new();
        for (_, _, id) in entries {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids.join(",")
    }

    pub(super) fn cached_available_editor_ids_for_path(&self, path: &Path) -> String {
        {
            let cache = self.active_editor_ids_cache.borrow();
            if let Some((revision, cached_path, ids)) = cache.as_ref() {
                if *revision == self.extensions_revision && cached_path == path {
                    return ids.clone();
                }
            }
        }
        let ids = self.available_editor_ids_for_path(path);
        *self.active_editor_ids_cache.borrow_mut() = Some((
            self.extensions_revision,
            path.to_path_buf(),
            ids.clone(),
        ));
        ids
    }

    /// Default editor id and picker rows for Reopen Editor With, computed
    /// from a single selector scan.
    pub(super) fn reopen_with_picker_entries(
        &self,
        path: &Path,
    ) -> (String, Vec<EditorPickerEntry>) {
        let matches = self.matching_custom_editors(path);
        let default_id = Self::default_editor_id_from_matches(&matches);
        let mut entries = vec![EditorPickerEntry {
            view_type: TEXT_EDITOR_VIEW_TYPE.to_string(),
            label: "Text Editor".to_string(),
            provider: "Built-in".to_string(),
        }];
        let mut seen: HashSet<String> = HashSet::from([TEXT_EDITOR_VIEW_TYPE.to_string()]);
        let mut matches = matches;
        matches.sort_by(|a, b| {
            b.rank
                .cmp(&a.rank)
                .then_with(|| b.specificity.cmp(&a.specificity))
        });
        for matched in matches {
            let view_type = matched.editor.view_type.trim().to_string();
            if view_type.is_empty() || !seen.insert(view_type.clone()) {
                continue;
            }
            let display = matched.editor.display_name.trim();
            let label = if display.is_empty() {
                view_type.clone()
            } else {
                display.to_string()
            };
            entries.push(EditorPickerEntry {
                view_type,
                label,
                provider: matched.provider,
            });
        }
        (default_id, entries)
    }

    /// Path and active editor view type of the editor currently shown.
    /// Returns `None` for untitled buffers, settings/keybindings tabs,
    /// regular webviews, and missing panels.
    pub(super) fn active_editor_target(&self) -> Option<(PathBuf, String)> {
        if self.settings_open || self.keybindings_open {
            return None;
        }
        if let Some(panel_id) = self.active_webview.as_deref() {
            let panel = self.ext_webviews.get(panel_id)?;
            let path = panel.resource_path.clone()?;
            return Some((path, panel.view_type.clone()));
        }
        let path = self.active_doc()?.doc.path.clone()?;
        Some((path, TEXT_EDITOR_VIEW_TYPE.to_string()))
    }

    pub(super) fn active_editor_id_for_path(&self, path: &Path) -> Option<String> {
        let (active_path, view_type) = self.active_editor_target()?;
        (active_path == path).then_some(view_type)
    }

    pub(super) fn open_reopen_with_picker(&mut self) -> bool {
        let Some((path, _)) = self.active_editor_target() else {
            return false;
        };
        self.reopen_with_path = Some(path);
        self.open_palette(PaletteMode::ReopenWith);
        true
    }

    pub(super) fn custom_editor_by_view_type(
        &self,
        view_type: &str,
    ) -> Option<CustomEditorContribution> {
        let requested = view_type.trim();
        if requested.is_empty() {
            return None;
        }
        self.extensions
            .iter()
            .filter(|ext| extension_is_available(ext))
            .flat_map(|ext| ext.custom_editors.iter())
            .find(|editor| editor.view_type.trim() == requested)
            .cloned()
    }

    pub(super) fn open_custom_editor_for_path(&mut self, path: &Path) -> bool {
        let Some(editor) = self.custom_editor_for_path(path) else {
            return false;
        };
        self.open_custom_editor_contribution(path, editor)
    }

    pub(super) fn open_custom_editor_for_view_type(
        &mut self,
        path: &Path,
        view_type: &str,
    ) -> bool {
        let requested = view_type.trim();
        let Some(editor) = self.custom_editor_by_view_type(requested) else {
            self.status_message = Some(format!(
                "Cannot open {}: custom editor \"{requested}\" is not available",
                path.display()
            ));
            return false;
        };
        if self.open_custom_editor_contribution(path, editor) {
            return true;
        }
        self.status_message = Some(format!(
            "Cannot open {}: custom editor \"{requested}\" is not available",
            path.display()
        ));
        false
    }

    fn open_custom_editor_contribution(
        &mut self,
        path: &Path,
        editor: CustomEditorContribution,
    ) -> bool {
        if !self.exthost_ready {
            return false;
        }
        let Some(host) = self.exthost.clone() else {
            return false;
        };
        if !path.is_file() {
            return false;
        }
        let view_type = editor.view_type.trim().to_string();
        if view_type.is_empty() {
            return false;
        }
        let panel_id = custom_editor_panel_id(&view_type, path);
        let title = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| {
                let display = editor.display_name.trim();
                if display.is_empty() {
                    view_type.clone()
                } else {
                    display.to_string()
                }
            });
        if self.ext_webviews.contains_key(&panel_id) {
            self.show_global_webview(&panel_id);
            return true;
        }
        // Only create/show the custom editor panel after the host accepted the
        // open request, so a stopped host falls back to the normal editor.
        if !host.open_custom_editor(&panel_id, &view_type, path, &title) {
            return false;
        }
        self.ext_webviews.insert(
            panel_id.clone(),
            super::ExtWebviewPanel {
                id: panel_id.clone(),
                view_type: view_type.clone(),
                title,
                resource_path: Some(path.to_path_buf()),
                ..Default::default()
            },
        );
        self.show_global_webview(&panel_id);
        true
    }
}

/// VS Code's `ViewIdentifierMap`: `viewsWelcome.view` aliases for built-in
/// viewlet IDs mapped to their canonical view IDs.
fn canonical_welcome_view_id(view: &str) -> &str {
    match view.trim() {
        "explorer" => "workbench.explorer.emptyView",
        "debug" => "workbench.debug.welcome",
        "scm" => "workbench.scm",
        "testing" => "workbench.view.testing",
        other => other,
    }
}

const MAX_VIEW_COMMAND_BYTES: usize = 1024;
const MAX_VIEW_COMMAND_ARGS: usize = 16;

/// Parse a welcome-link command target such as
/// `workbench.action.openSettings?%5B%22%40lang%3Ago%20onSave%22%5D`.
/// A JSON array in the percent-decoded query is spread into arguments; any
/// other JSON value is passed as a single argument; invalid JSON means no args.
fn parse_view_command(raw: &str) -> Option<(String, Vec<Value>)> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > MAX_VIEW_COMMAND_BYTES {
        return None;
    }
    let (id, query) = match raw.split_once('?') {
        Some((id, query)) => (id.trim(), Some(query)),
        None => (raw, None),
    };
    if id.is_empty() || id.len() > 256 {
        return None;
    }
    let mut args = Vec::new();
    if let Some(query) = query {
        if query.len() <= MAX_VIEW_COMMAND_BYTES {
            let decoded = crate::services::lsp::percent_decode(query);
            if decoded.len() <= MAX_VIEW_COMMAND_BYTES {
                match serde_json::from_str::<Value>(&decoded) {
                    Ok(Value::Array(items)) => {
                        args = items.into_iter().take(MAX_VIEW_COMMAND_ARGS).collect();
                    }
                    Ok(value) => args.push(value),
                    Err(_) => {}
                }
            }
        }
    }
    Some((id.to_string(), args))
}

enum WelcomeSegment {
    Text(String),
    Icon(String),
    Command(String, String),
    Url(String, String),
}

fn parse_welcome_line(line: &str) -> Vec<WelcomeSegment> {
    let text: String = line.chars().take(4096).collect();
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
            if let Some(close_rel) = text[i + 2..].find(')') {
                let name = &text[i + 2..i + 2 + close_rel];
                if !name.is_empty()
                    && name.len() <= 64
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
                {
                    if !buf.is_empty() {
                        out.push(WelcomeSegment::Text(std::mem::take(&mut buf)));
                    }
                    out.push(WelcomeSegment::Icon(name.to_string()));
                    i = i + 2 + close_rel + 1;
                    continue;
                }
            }
        }
        if bytes[i] == b'[' {
            if let Some(label_close_rel) = text[i + 1..].find("](") {
                let label_end = i + 1 + label_close_rel;
                let target_start = label_end + 2;
                if let Some(paren_rel) = text[target_start..].find(')') {
                    let label = &text[i + 1..label_end];
                    let target = &text[target_start..target_start + paren_rel];
                    if !label.is_empty() && target.len() <= 2048 {
                        if let Some(command) = target.strip_prefix("command:") {
                            let command = command.trim();
                            if !command.is_empty() && command.len() <= MAX_VIEW_COMMAND_BYTES {
                                if !buf.is_empty() {
                                    out.push(WelcomeSegment::Text(std::mem::take(&mut buf)));
                                }
                                out.push(WelcomeSegment::Command(
                                    label.to_string(),
                                    command.to_string(),
                                ));
                                i = target_start + paren_rel + 1;
                                continue;
                            }
                        } else if validate_external_uri(target).is_ok() {
                            if !buf.is_empty() {
                                out.push(WelcomeSegment::Text(std::mem::take(&mut buf)));
                            }
                            out.push(WelcomeSegment::Url(
                                label.to_string(),
                                target.to_string(),
                            ));
                            i = target_start + paren_rel + 1;
                            continue;
                        }
                    }
                }
            }
        }
        if let Some(ch) = text[i..].chars().next() {
            buf.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    if !buf.is_empty() {
        out.push(WelcomeSegment::Text(buf));
    }
    out
}

const TEXT_EDITOR_VIEW_TYPE: &str = "default";

/// A matching custom editor contribution with its resolved priority rank and
/// provider display name.
struct MatchedCustomEditor {
    editor: CustomEditorContribution,
    rank: u8,
    /// Longest matching selector glob length, matching VS Code's
    /// `findMatchingEditors` tie-break among equal-priority editors.
    specificity: usize,
    provider: String,
}

/// One row of the Reopen Editor With picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EditorPickerEntry {
    pub view_type: String,
    pub label: String,
    pub provider: String,
}

/// VS Code's `priorityToRank` for custom editor priorities. Contribution
/// parsing rejects unknown priorities (falling back to `default`) and maps
/// `builtin` to `default` for non-builtin extensions, so both resolve to rank 4.
fn custom_editor_priority_rank(priority: Option<&str>) -> u8 {
    match priority.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) if value.eq_ignore_ascii_case("option") => 1,
        Some(value) if value.eq_ignore_ascii_case("explicit") => 0,
        _ => 4,
    }
}

fn extension_provider_name(ext: &ExtensionInfo) -> String {
    let display = ext.display_name.trim();
    if !display.is_empty() {
        display.to_string()
    } else if !ext.id.trim().is_empty() {
        ext.id.trim().to_string()
    } else {
        ext.name.trim().to_string()
    }
}

/// Returns `Some(longest_matching_glob_len)` when `selector` matches `path`.
fn custom_selector_match_specificity(
    selector: &CustomEditorSelector,
    path: &Path,
    file_name: &str,
    language: &str,
) -> Option<usize> {
    let mut had_criteria = false;
    let mut specificity = 0usize;
    if let Some(scheme) = selector
        .scheme
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        had_criteria = true;
        if !scheme.eq_ignore_ascii_case("file") {
            return None;
        }
    }
    if let Some(language_filter) = selector
        .language
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        had_criteria = true;
        if !language_filter.eq_ignore_ascii_case(language) {
            return None;
        }
    }
    let full = path.to_string_lossy();
    if let Some(pattern) = selector
        .filename_pattern
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        had_criteria = true;
        if !glob_pattern_matches(pattern, file_name) && !glob_pattern_matches(pattern, &full) {
            return None;
        }
        specificity = specificity.max(pattern.len());
    }
    if let Some(pattern) = selector
        .glob
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        had_criteria = true;
        if !glob_pattern_matches(pattern, &full) && !glob_pattern_matches(pattern, file_name) {
            return None;
        }
        specificity = specificity.max(pattern.len());
    }
    had_criteria.then_some(specificity)
}

/// Match a custom-editor selector glob against a path or file name using
/// `globset` (supporting `**`, `?`, character classes and braces). `*` does
/// not cross path separators; callers also test the basename separately.
fn glob_pattern_matches(pattern: &str, text: &str) -> bool {
    let raw = pattern.trim();
    if raw.is_empty() || raw.len() > 4096 {
        return false;
    }
    let pattern = raw.replace('\\', "/");
    let pattern = pattern.trim_start_matches("./").trim_start_matches('/');
    if pattern.is_empty() {
        return false;
    }
    let text = text.replace('\\', "/");
    let text = text.trim_start_matches('/');
    let Ok(glob) = globset::GlobBuilder::new(pattern)
        .case_insensitive(false)
        .literal_separator(true)
        .backslash_escape(false)
        .empty_alternates(true)
        .allow_unclosed_class(true)
        .build()
    else {
        return false;
    };
    let matcher = glob.compile_matcher();
    if matcher.is_match(text) {
        return true;
    }
    text.rsplit('/')
        .next()
        .is_some_and(|name| !name.is_empty() && matcher.is_match(name))
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn custom_editor_panel_id(view_type: &str, path: &Path) -> String {
    let mut slug = String::new();
    for ch in view_type.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "editor" } else { slug };
    let key = path.to_string_lossy();
    format!(
        "custom-editor-{}-{:016x}",
        slug,
        fnv1a_64(key.as_bytes())
    )
}

pub(super) fn serialize_path_uri(path: &Path) -> Value {
    serde_json::json!({
        "$bucodeUri": true,
        "scheme": "file",
        "authority": "",
        "path": path.to_string_lossy(),
        "query": "",
        "fragment": "",
    })
}

fn context_group_parts(group: &str) -> (&str, f64) {
    match group.rfind('@') {
        Some(idx) if idx > 0 => {
            let base = &group[..idx];
            let suffix = group[idx + 1..].trim();
            let order = suffix.parse::<f64>().unwrap_or(0.0);
            let order = if order.is_finite() && order != 0.0 {
                order
            } else {
                0.0
            };
            (base, order)
        }
        _ => (group, 0.0),
    }
}

/// ASCII characters in JS `String.prototype.localeCompare` order (en-US ICU
/// collation): punctuation, digits, then letters. Case is a tertiary weight so
/// both cases share a primary rank and lowercase sorts before uppercase.
const ASCII_COLLATION_ORDER: &[u8] =
    b" _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$0123456789abcdefghijklmnopqrstuvwxyz";

static ASCII_COLLATION_PRIMARY: LazyLock<[u16; 128]> = LazyLock::new(|| {
    let mut ranks = [u16::MAX; 128];
    for (rank, &ch) in ASCII_COLLATION_ORDER.iter().enumerate() {
        ranks[ch as usize] = rank as u16;
        if ch.is_ascii_lowercase() {
            ranks[ch.to_ascii_uppercase() as usize] = rank as u16;
        }
    }
    ranks
});

fn ascii_collation_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if !a.is_ascii() || !b.is_ascii() {
        return a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b));
    }
    let ranks = &*ASCII_COLLATION_PRIMARY;
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    for (&x, &y) in ab.iter().zip(bb) {
        let rx = ranks[x as usize];
        let ry = ranks[y as usize];
        if rx != ry {
            return rx.cmp(&ry);
        }
    }
    let len_cmp = ab.len().cmp(&bb.len());
    if len_cmp != Ordering::Equal {
        return len_cmp;
    }
    for (&x, &y) in ab.iter().zip(bb) {
        if x != y {
            let x_upper = x.is_ascii_uppercase();
            let y_upper = y.is_ascii_uppercase();
            if x_upper != y_upper {
                return if x_upper {
                    Ordering::Greater
                } else {
                    Ordering::Less
                };
            }
        }
    }
    Ordering::Equal
}

fn alt_modifier_active(modifiers: Modifiers) -> bool {
    modifiers.alt || (cfg!(not(target_os = "macos")) && modifiers.shift)
}

#[derive(Clone)]
enum MenuOwner {
    Context(super::ContextMenuTarget),
    ExtView,
    EditorTab { group: usize },
    ScmMore,
}

impl MenuOwner {
    fn render_short_title(&self) -> bool {
        matches!(self, MenuOwner::ExtView | MenuOwner::EditorTab { .. })
    }
}

#[derive(Clone)]
struct MenuAltAction {
    command: String,
    label: String,
    short_label: Option<String>,
    enabled: bool,
}

impl MenuAltAction {
    fn display_label(&self, render_short_title: bool) -> &str {
        if render_short_title {
            self.short_label.as_deref().unwrap_or(&self.label)
        } else {
            &self.label
        }
    }
}

#[derive(Clone)]
struct ContextMenuNode {
    command: String,
    submenu: Option<String>,
    /// Unique DOM id suffix for this row. Repeated command/submenu
    /// contributions in one menu (e.g. a `navigation` action repeated in an
    /// overflow group) get a numeric suffix while the first keeps the raw id.
    id_key: String,
    /// Full command title (or submenu label). Context menus, SCM menus, and
    /// tree inline actions render this label.
    label: String,
    /// Command `shortTitle` when declared. View title and editor title
    /// toolbars render this label (`renderShortTitle: true` in VS Code).
    short_label: Option<String>,
    key: String,
    icon: Option<String>,
    extension: Option<String>,
    group: String,
    is_extension: bool,
    /// False when a contributed command's `enablement`/`when` gate evaluates
    /// to false (disabled menu rows stay visible but cannot be invoked).
    enabled: bool,
    alt: Option<MenuAltAction>,
    children: Vec<ContextMenuNode>,
}

impl ContextMenuNode {
    fn display_label(&self, render_short_title: bool) -> &str {
        if render_short_title {
            self.short_label.as_deref().unwrap_or(&self.label)
        } else {
            &self.label
        }
    }

    /// Tooltip text for a toolbar item/row. Mirrors VS Code's
    /// `MenuEntryActionViewItem.getTooltip` alt hint when the alt action is
    /// available; `None` when no alt action is enabled.
    fn alt_tooltip(&self, render_short_title: bool) -> Option<String> {
        let alt = self.alt.as_ref().filter(|alt| alt.enabled)?;
        Some(format!(
            "{}\n[Alt] {}",
            self.display_label(render_short_title),
            alt.display_label(render_short_title)
        ))
    }
}

const MAX_MENU_SUBMENU_DEPTH: usize = 6;

/// Per-render inline-action cache for one extension tree view.
///
/// `view/item/context` contributions are pre-filtered once per tree render and
/// evaluated per unique `(contextValue, resourceUri)` pair instead of once per
/// visible row (up to `MAX_EXT_TREE_ROWS` rows would otherwise re-scan every
/// extension menu and re-parse the same `when` clauses each frame).
struct TreeInlineMenuCache<'a> {
    candidates: Vec<(&'a ExtensionInfo, &'a MenuContribution)>,
    rows: HashMap<
        (Option<String>, Option<String>),
        (crate::model::keymap::KeyContext, Vec<ContextMenuNode>),
    >,
}

impl Workbench {
    fn sort_menu_nodes(nodes: &mut Vec<ContextMenuNode>) {
        // Mirrors VS Code's `MenuInfo.compareMenuItems`: empty group last,
        // `navigation` first, lexical group order, numeric priority, then full
        // command/submenu title; ties keep registration order (stable sort).
        nodes.sort_by(|a, b| {
            let (ga, oa) = context_group_parts(&a.group);
            let (gb, ob) = context_group_parts(&b.group);
            let group_order = if ga != gb {
                if ga.is_empty() {
                    std::cmp::Ordering::Greater
                } else if gb.is_empty() {
                    std::cmp::Ordering::Less
                } else if ga == "navigation" {
                    std::cmp::Ordering::Less
                } else if gb == "navigation" {
                    std::cmp::Ordering::Greater
                } else {
                    ascii_collation_cmp(ga, gb)
                }
            } else {
                std::cmp::Ordering::Equal
            };
            group_order
                .then_with(|| oa.total_cmp(&ob))
                .then_with(|| ascii_collation_cmp(&a.label, &b.label))
        });
    }

    fn menu_contribution_node(
        &self,
        ext: &ExtensionInfo,
        menu: &MenuContribution,
        ctx: &crate::model::keymap::KeyContext,
        depth: usize,
        occurrences: &mut HashMap<String, usize>,
    ) -> Option<ContextMenuNode> {
        let when = menu.when.as_deref().map(str::trim).unwrap_or("");
        if !when.is_empty() && !ctx.eval(when) {
            return None;
        }
        let submenu_id = menu.submenu.as_deref().map(str::trim).unwrap_or("");
        if !submenu_id.is_empty() {
            let occurrence = occurrences
                .entry(format!("submenu:{submenu_id}"))
                .or_insert(0);
            *occurrence += 1;
            let id_key = if *occurrence == 1 {
                submenu_id.to_string()
            } else {
                format!("{submenu_id}-{occurrence}")
            };
            let submenu = ext.submenus.iter().find(|s| s.id == submenu_id);
            let label = submenu
                .map(|s| s.label.clone())
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| submenu_id.to_string());
            let icon = submenu.and_then(|s| s.icon.clone());
            let children = if depth < MAX_MENU_SUBMENU_DEPTH {
                self.build_menu_nodes(submenu_id, ctx, depth + 1)
            } else {
                Vec::new()
            };
            return Some(ContextMenuNode {
                command: String::new(),
                submenu: Some(submenu_id.to_string()),
                id_key,
                label,
                short_label: None,
                key: String::new(),
                icon,
                extension: Some(ext.id.clone()),
                group: menu.group.clone().unwrap_or_default(),
                is_extension: true,
                enabled: true,
                alt: None,
                children,
            });
        }
        if menu.command.is_empty() {
            return None;
        }
        let occurrence = occurrences
            .entry(format!("command:{}", menu.command))
            .or_insert(0);
        *occurrence += 1;
        let id_key = if *occurrence == 1 {
            menu.command.clone()
        } else {
            format!("{}-{}", menu.command, occurrence)
        };
        let meta = self.ext_command_metadata(&menu.command);
        let enabled = meta.is_none_or(|cmd| Self::command_contribution_enabled(cmd, ctx));
        let label = meta
            .map(|cmd| cmd.title.clone())
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| menu.command.clone());
        let short_label = meta
            .and_then(|cmd| cmd.short_title.as_deref())
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_string);
        // VS Code drops an undeclared alt command during manifest conversion;
        // only declared command metadata can become an alt action.
        let alt = menu
            .alt
            .as_deref()
            .map(str::trim)
            .filter(|alt| !alt.is_empty())
            .and_then(|alt_command| {
                let alt_meta = self.ext_command_metadata(alt_command)?;
                let label = if alt_meta.title.trim().is_empty() {
                    alt_command.to_string()
                } else {
                    alt_meta.title.clone()
                };
                let short_label = alt_meta
                    .short_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|title| !title.is_empty())
                    .map(str::to_string);
                Some(MenuAltAction {
                    command: alt_command.to_string(),
                    label,
                    short_label,
                    enabled: Self::command_contribution_enabled(alt_meta, ctx),
                })
            });
        let icon = menu
            .icon
            .clone()
            .or_else(|| meta.and_then(|cmd| cmd.icon.clone()));
        let key = self
            .keymap
            .display_for(&menu.command)
            .unwrap_or("")
            .to_string();
        Some(ContextMenuNode {
            command: menu.command.clone(),
            submenu: None,
            id_key,
            label,
            short_label,
            key,
            icon,
            extension: Some(ext.id.clone()),
            group: menu.group.clone().unwrap_or_default(),
            is_extension: true,
            enabled,
            alt,
            children: Vec::new(),
        })
    }

    fn build_menu_nodes(
        &self,
        location: &str,
        ctx: &crate::model::keymap::KeyContext,
        depth: usize,
    ) -> Vec<ContextMenuNode> {
        let mut nodes = Vec::new();
        // VS Code's MenuService preserves repeated contributions of the same
        // command or submenu in one location (extensions rely on this to list
        // a navigation command both inline and in the overflow group).
        let mut occurrences: HashMap<String, usize> = HashMap::new();
        for ext in self
            .extensions
            .iter()
            .filter(|ext| extension_is_available(ext))
        {
            for menu in &ext.menus {
                if menu.location != location {
                    continue;
                }
                if let Some(node) =
                    self.menu_contribution_node(ext, menu, ctx, depth, &mut occurrences)
                {
                    nodes.push(node);
                }
            }
        }
        Self::sort_menu_nodes(&mut nodes);
        nodes
    }

    fn tree_inline_menu_cache(&self) -> TreeInlineMenuCache<'_> {
        let mut candidates = Vec::new();
        for ext in self
            .extensions
            .iter()
            .filter(|ext| extension_is_available(ext))
        {
            for menu in &ext.menus {
                if menu.location != "view/item/context" {
                    continue;
                }
                let base = menu
                    .group
                    .as_deref()
                    .map(context_group_parts)
                    .map(|(base, _)| base)
                    .unwrap_or("");
                if base != "navigation" && base != "inline" {
                    continue;
                }
                candidates.push((ext, menu));
            }
        }
        TreeInlineMenuCache {
            candidates,
            rows: HashMap::new(),
        }
    }

    fn key_context_for_tree_item(
        &self,
        view_id: &str,
        context_value: Option<&str>,
        resource_uri: Option<&str>,
    ) -> crate::model::keymap::KeyContext {
        let mut ctx = match resource_uri {
            Some(uri) if uri.starts_with("file://") => {
                let path = Path::new(&uri["file://".len()..]);
                self.key_context_for_path(path, false)
            }
            Some(path) if !path.contains("://") => {
                self.key_context_for_path(Path::new(path), false)
            }
            _ => self.key_context(),
        };
        ctx.explorer_focus = true;
        ctx.sidebar_focus = true;
        ctx.editor_focus = false;
        ctx.editor_text_focus = false;
        ctx.focused_view = Some(view_id.to_string());
        ctx.extra
            .insert("view".to_string(), serde_json::json!(view_id));
        if let Some(value) = context_value {
            ctx.extra
                .insert("viewItem".to_string(), serde_json::json!(value));
        }
        ctx
    }

    fn tree_item_menu_args(view_id: &str, handle: &str) -> Vec<Value> {
        vec![serde_json::json!({
            "$bucodeTreeItem": true,
            "viewId": view_id,
            "handle": handle,
        })]
    }

    fn render_tree_row_inline_actions(
        &self,
        view_id: &str,
        node: &super::ExtTreeItemNode,
        cache: &mut TreeInlineMenuCache<'_>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if cache.candidates.is_empty() {
            return Vec::new();
        }
        let key = (node.context_value.clone(), node.resource_uri.clone());
        if !cache.rows.contains_key(&key) {
            let ctx = self.key_context_for_tree_item(
                view_id,
                node.context_value.as_deref(),
                node.resource_uri.as_deref(),
            );
            let mut occurrences = HashMap::new();
            let mut nodes = Vec::new();
            for (ext, menu) in &cache.candidates {
                if let Some(menu_node) = self.menu_contribution_node(
                    ext,
                    menu,
                    &ctx,
                    0,
                    &mut occurrences,
                ) {
                    nodes.push(menu_node);
                }
            }
            Self::sort_menu_nodes(&mut nodes);
            cache.rows.insert(key.clone(), (ctx, nodes));
        }
        let (ctx, nodes) = cache.rows.get(&key).expect("row menu cached above");
        let args = Self::tree_item_menu_args(view_id, &node.handle);
        let mut actions = Vec::with_capacity(nodes.len());
        for menu_node in nodes {
            if menu_node.id_key.is_empty() {
                continue;
            }
            let id = format!(
                "ext-tree-action-{view_id}-{}-{}",
                node.handle, menu_node.id_key
            );
            actions.push(
                self.render_ext_inline_button(
                    menu_node,
                    id,
                    "ext-view-action",
                    false,
                    ctx,
                    &args,
                    cx,
                )
                .into_any_element(),
            );
        }
        actions
    }

    fn menu_submenus_mut(&mut self, owner: &MenuOwner) -> Option<&mut Vec<String>> {
        match owner {
            MenuOwner::Context(_) => self.context_menu.as_mut().map(|menu| &mut menu.submenus),
            MenuOwner::ExtView => self.ext_view_menu.as_mut().map(|menu| &mut menu.submenus),
            MenuOwner::EditorTab { .. } => Some(&mut self.editor_tab_menu_submenus),
            MenuOwner::ScmMore => Some(&mut self.scm_more_submenus),
        }
    }

    fn menu_click_args(&self, owner: &MenuOwner) -> Vec<Value> {
        match owner {
            MenuOwner::Context(target) => match target {
                super::ContextMenuTarget::Editor => self
                    .active_doc()
                    .and_then(|open| open.doc.path.clone())
                    .map(|path| vec![serialize_path_uri(&path)])
                    .unwrap_or_default(),
                super::ContextMenuTarget::EditorTab { doc, .. } => self
                    .docs
                    .get(*doc)
                    .and_then(|open| open.doc.path.clone())
                    .map(|path| vec![serialize_path_uri(&path)])
                    .unwrap_or_default(),
                super::ContextMenuTarget::WebviewTab { panel_id } => self
                    .ext_webviews
                    .get(panel_id)
                    .and_then(|panel| panel.resource_path.as_deref())
                    .map(|path| vec![serialize_path_uri(path)])
                    .unwrap_or_default(),
                super::ContextMenuTarget::Explorer { path, .. } => {
                    vec![serialize_path_uri(path)]
                }
                super::ContextMenuTarget::ExtTreeItem {
                    view_id, handle, ..
                } => Self::tree_item_menu_args(view_id, handle),
                super::ContextMenuTarget::ExtMenu { args, .. } => args.clone(),
            },
            MenuOwner::EditorTab { group } => self.editor_title_args_for_group(*group),
            MenuOwner::ScmMore => self.scm_title_args(),
            MenuOwner::ExtView => Vec::new(),
        }
    }

    fn render_menu_node(
        &self,
        node: &ContextMenuNode,
        owner: MenuOwner,
        open_submenus: &[String],
        cx: &mut Context<Self>,
    ) -> Div {
        let is_submenu = node.submenu.is_some();
        let submenu_open = node
            .submenu
            .as_deref()
            .is_some_and(|id| open_submenus.iter().any(|open| open == id));
        let row_id = if node.submenu.is_some() {
            format!("menu-submenu-{}", node.id_key)
        } else {
            match (&owner, node.is_extension) {
                (MenuOwner::Context(_), true) => {
                    format!("context-menu-ext-{}", node.id_key)
                }
                (MenuOwner::Context(_), false) => format!("context-menu-{}", node.id_key),
                (MenuOwner::ExtView, true) => {
                    format!("ext-view-menu-ext-{}", node.id_key)
                }
                (MenuOwner::ExtView, false) => format!("ext-view-menu-{}", node.id_key),
                (MenuOwner::EditorTab { .. }, true) => {
                    format!("editor-tab-menu-ext-{}", node.id_key)
                }
                (MenuOwner::EditorTab { .. }, false) => {
                    format!("editor-tab-menu-{}", node.id_key)
                }
                (MenuOwner::ScmMore, true) => format!("scm-more-ext-{}", node.id_key),
                (MenuOwner::ScmMore, false) => format!("scm-more-{}", node.id_key),
            }
        };
        let render_short_title = owner.render_short_title();
        let mut row = div()
            .id(row_id)
            .class(if is_submenu {
                "menu-row menu-row-submenu"
            } else if node.enabled {
                "menu-row"
            } else {
                "menu-row menu-row-disabled"
            });
        if let Some(tooltip) = node.alt_tooltip(render_short_title) {
            row = row.title(tooltip);
        }
        if let Some(icon) = node.icon.as_deref().and_then(|icon| {
            self.ext_command_icon_el(node.extension.as_deref(), icon)
        }) {
            row = row.child(icon);
        }
        row = row.child(
            span()
                .class("menu-row-label")
                .child(node.display_label(render_short_title).to_string()),
        );
        if is_submenu {
            row = row.child(
                div()
                    .class("menu-chevron")
                    .child(icons::icon(if submenu_open {
                        icons::CHEVRON_DOWN
                    } else {
                        icons::CHEVRON_RIGHT
                    })),
            );
        } else if !node.key.is_empty() {
            row = row.child(span().class("mkey").child(node.key.clone()));
        }
        if let Some(submenu_id) = node.submenu.clone() {
            let owner_toggle = owner.clone();
            row = row.on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if let Some(submenus) = this.menu_submenus_mut(&owner_toggle) {
                    if submenus.last().map(String::as_str) == Some(submenu_id.as_str()) {
                        submenus.pop();
                    } else {
                        submenus.push(submenu_id.clone());
                    }
                }
                cx.notify();
            }));
        } else if node.enabled {
            let click_command = node.command.clone();
            let is_extension = node.is_extension;
            let alt_action = node.alt.clone();
            let click_owner = owner.clone();
            row = row.on_click(cx.listener(move |this, e: &ClickEvent, window, cx| {
                cx.stop_propagation();
                let alt_command = alt_action
                    .as_ref()
                    .filter(|alt| alt.enabled && alt_modifier_active(e.up.modifiers))
                    .map(|alt| alt.command.as_str());
                let command = alt_command.unwrap_or(click_command.as_str());
                match &click_owner {
                    MenuOwner::ExtView => {
                        this.ext_view_menu = None;
                        this.queue_view_command(command, cx);
                        return;
                    }
                    MenuOwner::Context(_) => {
                        this.context_menu = None;
                    }
                    MenuOwner::EditorTab { group } => {
                        this.editor_tab_menu = None;
                        this.editor_tab_menu_submenus.clear();
                        if this.split.is_some() {
                            this.focus_editor_group(*group);
                        }
                    }
                    MenuOwner::ScmMore => {
                        this.scm_more_open = false;
                        this.scm_more_submenus.clear();
                    }
                }
                if let MenuOwner::Context(super::ContextMenuTarget::EditorTab {
                    group,
                    doc,
                }) = &click_owner
                {
                    this.focus_editor_group(*group);
                    this.activate_doc(*doc);
                }
                if is_extension || alt_command.is_some() {
                    let args = this.menu_click_args(&click_owner);
                    this.run_extension_command_with_args(command, args, cx);
                } else {
                    this.execute_command(command, window, cx);
                }
            }));
        }
        if is_submenu {
            let mut wrap = div().class("menu-node-submenu").child(row);
            if submenu_open {
                let mut children = div().class("menu-submenu-children");
                if node.children.is_empty() {
                    children =
                        children.child(div().class("menu-row menu-row-empty").child("No items"));
                } else {
                    for child in &node.children {
                        children = children.child(self.render_menu_node(
                            child,
                            owner.clone(),
                            open_submenus,
                            cx,
                        ));
                    }
                }
                wrap = wrap.child(children);
            }
            return wrap;
        }
        row
    }

    fn ext_command_metadata(&self, command: &str) -> Option<&CommandContribution> {
        self.ext_commands
            .iter()
            .find(|cmd| cmd.command == command)
    }

    /// Evaluate a contributed command's `enablement` (and nonstandard `when`)
    /// expressions against a context.
    pub(super) fn command_contribution_enabled(
        meta: &CommandContribution,
        ctx: &crate::model::keymap::KeyContext,
    ) -> bool {
        for expr in [meta.enablement.as_deref(), meta.when.as_deref()]
            .into_iter()
            .flatten()
        {
            let expr = expr.trim();
            if !expr.is_empty() && !ctx.eval(expr) {
                return false;
            }
        }
        true
    }

    /// Whether an extension-contributed command may be invoked from UI or
    /// keybindings in `ctx`. Built-in/unknown commands are always enabled.
    pub(super) fn extension_command_enabled(
        &self,
        command: &str,
        ctx: &crate::model::keymap::KeyContext,
    ) -> bool {
        self.ext_command_metadata(command)
            .is_none_or(|meta| Self::command_contribution_enabled(meta, ctx))
    }

    fn command_palette_menus_visible(
        &self,
        command: &str,
        ctx: &crate::model::keymap::KeyContext,
    ) -> bool {
        let mut has_entries = false;
        for ext in self
            .extensions
            .iter()
            .filter(|ext| extension_is_available(ext))
        {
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

    /// Whether `command` should be listed in the command palette after
    /// applying `enablement` and `contributes.menus.commandPalette` entries.
    /// `meta` is the command's contribution when the caller already holds it,
    /// avoiding a linear extension-command lookup per palette item.
    pub(super) fn command_palette_visible_for(
        &self,
        command: &str,
        meta: Option<&CommandContribution>,
        ctx: &crate::model::keymap::KeyContext,
    ) -> bool {
        if command == "workbench.action.closeFolder" && self.workspace.root.is_none() {
            return false;
        }
        if command == "file.reopen_with" && !ctx.eval("activeEditorAvailableEditorIds") {
            return false;
        }
        if meta.is_some_and(|meta| !Self::command_contribution_enabled(meta, ctx)) {
            return false;
        }
        self.command_palette_menus_visible(command, ctx)
    }

    pub(super) fn open_ext_menu_at(
        &mut self,
        location: &str,
        ctx: &crate::model::keymap::KeyContext,
        args: Vec<Value>,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) -> bool {
        let nodes = self.build_menu_nodes(location, ctx, 0);
        if nodes.is_empty() {
            return false;
        }
        self.context_menu = Some(super::ContextMenuState {
            x,
            y,
            target: super::ContextMenuTarget::ExtMenu {
                location: location.to_string(),
                ctx: ctx.clone(),
                args,
            },
            submenus: Vec::new(),
        });
        cx.notify();
        true
    }

    fn render_ext_inline_button(
        &self,
        node: &ContextMenuNode,
        id: String,
        class: &'static str,
        render_short_title: bool,
        ctx: &crate::model::keymap::KeyContext,
        args: &[Value],
        cx: &mut Context<Self>,
    ) -> Div {
        let class = if node.enabled {
            class.to_string()
        } else {
            format!("{class} action-disabled")
        };
        let display_label = node.display_label(render_short_title);
        let tooltip = node
            .alt_tooltip(render_short_title)
            .unwrap_or_else(|| display_label.to_string());
        let mut btn = div().id(id.clone()).class(class).title(tooltip);
        if let Some(icon_el) = node.icon.as_deref().and_then(|icon| {
            self.ext_command_icon_el(node.extension.as_deref(), icon)
        }) {
            btn = btn.child(icon_el);
        } else {
            let short: String = display_label.chars().take(24).collect();
            btn = btn.child(span().class("ext-view-action-label").child(short));
        }
        if let Some(submenu_id) = node.submenu.clone() {
            let open_ctx = ctx.clone();
            let open_args = args.to_vec();
            let click_id = id;
            btn = btn.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    let (x, y) = window
                        .bounds_of(&click_id)
                        .map(|b| (b.origin.x, b.origin.y + b.size.height))
                        .unwrap_or((8.0, 8.0));
                    this.open_ext_menu_at(
                        &submenu_id,
                        &open_ctx,
                        open_args.clone(),
                        x,
                        y,
                        cx,
                    );
                    cx.notify();
                }),
            );
        } else if !node.command.is_empty() && node.enabled {
            let click_command = node.command.clone();
            let alt_action = node.alt.clone();
            let click_args = args.to_vec();
            btn = btn.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    let alt_command = alt_action
                        .as_ref()
                        .filter(|alt| alt.enabled && alt_modifier_active(e.modifiers))
                        .map(|alt| alt.command.as_str());
                    let command = alt_command.unwrap_or(click_command.as_str());
                    this.run_extension_command_with_args(command, click_args.clone(), cx);
                }),
            );
        } else {
            // Disabled inline actions still consume clicks so they do not
            // activate the surrounding row/header control.
            btn = btn.on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| {
                    cx.stop_propagation();
                }),
            );
        }
        // The action runs on mouse-down; consume the separate click event too
        // so it never bubbles into the surrounding tree row/header handler.
        btn.on_click(cx.listener(|_, _, _, cx| {
            cx.stop_propagation();
        }))
    }

    /// Whether any available extension contributes an inline/navigation action
    /// at `location`. Used to skip per-row context/argument building when a
    /// location has no inline actions (for example SCM folder rows).
    pub(super) fn has_inline_menu_location(&self, location: &str) -> bool {
        self.extensions
            .iter()
            .filter(|ext| extension_is_available(ext))
            .flat_map(|ext| ext.menus.iter())
            .any(|menu| {
                if menu.location != location {
                    return false;
                }
                let base = menu
                    .group
                    .as_deref()
                    .map(context_group_parts)
                    .map(|(base, _)| base)
                    .unwrap_or("");
                base == "navigation" || base == "inline"
            })
    }

    /// Render matching inline (`navigation`/`inline`) actions for a
    /// contributed menu location.
    pub(super) fn render_menu_inline_actions(
        &self,
        location: &str,
        ctx: &crate::model::keymap::KeyContext,
        args: &[Value],
        id_prefix: &str,
        class: &'static str,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let nodes = self.build_menu_nodes(location, ctx, 0);
        let mut actions = Vec::new();
        for node in nodes {
            let base = context_group_parts(&node.group).0;
            if base != "navigation" && base != "inline" {
                continue;
            }
            let key = node.id_key.clone();
            if key.is_empty() {
                continue;
            }
            let id = format!("{id_prefix}-{key}");
            actions.push(
                self.render_ext_inline_button(&node, id, class, false, ctx, args, cx)
                    .into_any_element(),
            );
        }
        actions
    }

    fn editor_title_context_for_doc(
        &self,
        doc: Option<usize>,
    ) -> crate::model::keymap::KeyContext {
        if let Some(panel_id) = self.active_webview.as_deref() {
            if let Some(panel) = self.ext_webviews.get(panel_id) {
                return self.key_context_for_webview_panel(panel);
            }
        }
        match doc {
            Some(doc) => self.key_context_for_editor_tab(doc),
            None => self.key_context(),
        }
    }

    fn editor_title_args_for_doc(&self, doc: Option<usize>) -> Vec<Value> {
        if let Some(panel_id) = self.active_webview.as_deref() {
            if let Some(panel) = self.ext_webviews.get(panel_id) {
                return panel
                    .resource_path
                    .as_deref()
                    .map(|path| vec![serialize_path_uri(path)])
                    .unwrap_or_default();
            }
        }
        doc.and_then(|idx| self.docs.get(idx))
            .and_then(|open| open.doc.path.clone())
            .map(|path| vec![serialize_path_uri(&path)])
            .unwrap_or_default()
    }

    fn editor_title_group_doc(&self, group: usize) -> Option<usize> {
        if let Some(split) = self.split.as_ref() {
            let g = split.groups.get(group)?;
            if split.active_group == group {
                return self
                    .active
                    .or(g.active)
                    .or_else(|| g.tabs.first().copied());
            }
            g.active
                .or_else(|| g.tabs.first().copied())
                .filter(|&idx| idx < self.docs.len())
        } else if group == 0 {
            self.active
        } else {
            None
        }
    }

    pub(super) fn editor_title_args_for_group(&self, group: usize) -> Vec<Value> {
        self.editor_title_args_for_doc(self.editor_title_group_doc(group))
    }

    pub(super) fn append_editor_title_inline_actions(
        &mut self,
        mut actions: Div,
        group: usize,
        doc_idx: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Div {
        let ctx = self.editor_title_context_for_doc(doc_idx);
        let args = self.editor_title_args_for_doc(doc_idx);
        let nodes = self.build_menu_nodes("editor/title", &ctx, 0);
        for node in nodes {
            let base = context_group_parts(&node.group).0;
            if base != "navigation" && base != "inline" {
                continue;
            }
            let key = node.id_key.clone();
            if key.is_empty() {
                continue;
            }
            let id = format!("editor-title-action-{group}-{key}");
            actions = actions.child(self.render_ext_inline_button(
                &node,
                id,
                "tabs-action editor-title-action",
                true,
                &ctx,
                &args,
                cx,
            ));
        }
        actions
    }

    pub(super) fn render_editor_title_overflow_extensions(
        &mut self,
        group: usize,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let ctx = self.editor_title_context_for_doc(self.editor_title_group_doc(group));
        let nodes = self.build_menu_nodes("editor/title", &ctx, 0);
        let open_submenus = self.editor_tab_menu_submenus.clone();
        let mut rows = Vec::new();
        for node in nodes {
            let base = context_group_parts(&node.group).0;
            if base == "navigation" || base == "inline" {
                continue;
            }
            rows.push(
                self.render_menu_node(
                    &node,
                    MenuOwner::EditorTab { group },
                    &open_submenus,
                    cx,
                )
                .into_any_element(),
            );
        }
        rows
    }

    pub(super) fn render_scm_title_overflow_extensions(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let ctx = self.scm_title_context();
        let nodes = self.build_menu_nodes("scm/title", &ctx, 0);
        let open_submenus = self.scm_more_submenus.clone();
        let mut rows = Vec::new();
        for node in nodes {
            let base = context_group_parts(&node.group).0;
            if base == "navigation" || base == "inline" {
                continue;
            }
            rows.push(
                self.render_menu_node(&node, MenuOwner::ScmMore, &open_submenus, cx)
                    .into_any_element(),
            );
        }
        rows
    }

    pub(super) fn open_webview_context_menu(
        &mut self,
        webview_id: &str,
        data_context: Option<&serde_json::Map<String, Value>>,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut ctx = self.key_context();
        for (key, value) in [
            ("webview", serde_json::json!(webview_id)),
            ("webviewId", serde_json::json!(webview_id)),
            ("webviewItem", serde_json::json!("")),
            ("webviewItemValue", serde_json::json!("")),
            ("webviewItemGroup", serde_json::json!("")),
            ("webviewItemsUnion", serde_json::json!("")),
            ("webviewItems", serde_json::json!([])),
            ("listMultiSelection", serde_json::json!(false)),
            ("listContiguousSelection", serde_json::json!(false)),
        ] {
            ctx.extra.insert(key.to_string(), value);
        }
        // `data-vscode-context` fields overlay the defaults, then webviewId is
        // forced to the provided view type as VS Code's context overlay does.
        if let Some(context) = data_context {
            for (key, value) in context {
                ctx.extra.insert(key.clone(), value.clone());
            }
        }
        ctx.extra
            .insert("webviewId".to_string(), serde_json::json!(webview_id));
        // Command arguments mirror VS Code getActionsContext: the merged data
        // context plus a forced `webview` view id.
        let mut action_context = data_context.cloned().unwrap_or_default();
        action_context.insert("webview".to_string(), serde_json::json!(webview_id));
        self.open_ext_menu_at(
            "webview/context",
            &ctx,
            vec![Value::Object(action_context)],
            x,
            y,
            cx,
        )
    }

    pub(super) fn open_remote_indicator_menu(
        &mut self,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut ctx = self.key_context();
        for (key, value) in [
            ("remoteName", serde_json::json!(false)),
            ("hideConnectCommands", serde_json::json!(false)),
            ("hideRebuildCommands", serde_json::json!(false)),
            ("virtualWorkspace", serde_json::json!(false)),
            ("canReopenLocally", serde_json::json!(false)),
            ("canReopenInWSL", serde_json::json!(false)),
            ("canReopenInSSH", serde_json::json!(false)),
            ("canReopenInTunnel", serde_json::json!(false)),
            ("createDevContainer", serde_json::json!(false)),
            (
                "gitOpenRepositoryCount",
                serde_json::json!(if self.git_status.is_repo { 1 } else { 0 }),
            ),
        ] {
            ctx.extra.insert(key.to_string(), value);
        }
        self.open_ext_menu_at(
            "statusBar/remoteIndicator",
            &ctx,
            Vec::new(),
            x,
            y,
            cx,
        )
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
            ContextMenuTarget::EditorTab { doc, .. } => {
                self.key_context_for_editor_tab(*doc)
            }
            ContextMenuTarget::Explorer { path, is_dir } => {
                self.key_context_for_path(path, *is_dir)
            }
            ContextMenuTarget::WebviewTab { panel_id } => self
                .ext_webviews
                .get(panel_id)
                .map(|panel| self.key_context_for_webview_panel(panel))
                .unwrap_or_else(|| self.key_context()),
            ContextMenuTarget::ExtTreeItem {
                view_id,
                context_value,
                resource_uri,
                ..
            } => self.key_context_for_tree_item(
                view_id,
                context_value.as_deref(),
                resource_uri.as_deref(),
            ),
            ContextMenuTarget::ExtMenu { ctx, .. } => ctx.clone(),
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
            ContextMenuTarget::EditorTab { .. } | ContextMenuTarget::WebviewTab { .. } => (
                "editor/title/context",
                &[
                    ("file.close_editor", "0_close@10"),
                    ("file.close_others", "0_close@20"),
                    ("file.close_saved", "0_close@30"),
                    ("file.close_all", "0_close@40"),
                    ("view.split_editor", "1_layout@10"),
                    ("view.split_editor_down", "1_layout@20"),
                    ("view.close_editor_group", "1_layout@30"),
                    ("file.reopen_with", "1_open@10"),
                    ("file.reopen_closed_editor", "2_reopen@10"),
                    ("file.revert", "2_reopen@20"),
                    ("explorer.reveal_in_os", "2_files@10"),
                    ("explorer.copy_path", "1_cutcopypaste@10"),
                    ("explorer.copy_relative_path", "1_cutcopypaste@20"),
                ],
            ),
            ContextMenuTarget::Explorer { .. } => (
                "explorer/context",
                &[
                    ("explorer.open_to_side", "0_open@10"),
                    ("explorer.reveal_in_os", "0_open@20"),
                    ("explorer.new_file", "1_modification@10"),
                    ("explorer.new_folder", "1_modification@20"),
                    ("explorer.rename", "2_rename@10"),
                    ("explorer.delete", "3_delete@10"),
                    ("explorer.reveal_active_file", "4_reveal@10"),
                    ("explorer.cut", "5_cutcopypaste@8"),
                    ("explorer.copy", "5_cutcopypaste@10"),
                    ("explorer.paste", "5_cutcopypaste@20"),
                    ("explorer.refresh", "5_refresh@10"),
                    ("explorer.collapse_folders", "5_refresh@20"),
                    ("explorer.copy_path", "6_copypath@10"),
                    ("explorer.copy_relative_path", "6_copypath@20"),
                ],
            ),
            ContextMenuTarget::ExtTreeItem { .. } => ("view/item/context", &[]),
            ContextMenuTarget::ExtMenu { location, .. } => (location.as_str(), &[]),
        };

        let mut nodes: Vec<ContextMenuNode> = Vec::new();
        for (command, group) in builtin_defs.iter() {
            // Explorer cut/copy/paste mirror VS Code's context-key guards:
            // the root cannot be cut/copied/renamed/deleted, and Paste only
            // appears on folders once a resource is on the Explorer clipboard.
            let suppressed = match *command {
                "explorer.cut" | "explorer.copy" | "explorer.rename" | "explorer.delete" => {
                    ctx.eval("explorerResourceIsRoot")
                }
                "explorer.paste" => {
                    !ctx.eval("fileCopied") || !ctx.eval("explorerResourceIsFolder")
                }
                "file.reopen_with" => !ctx.eval("activeEditorAvailableEditorIds"),
                _ => false,
            };
            if suppressed {
                continue;
            }
            if let Some(cmd) = crate::model::commands::find(command) {
                nodes.push(ContextMenuNode {
                    command: cmd.id.to_string(),
                    submenu: None,
                    id_key: cmd.id.to_string(),
                    label: cmd.title.to_string(),
                    short_label: None,
                    key: cmd.keybinding.unwrap_or("").to_string(),
                    icon: None,
                    extension: None,
                    group: (*group).to_string(),
                    is_extension: false,
                    enabled: true,
                    alt: None,
                    children: Vec::new(),
                });
            }
        }
        nodes.extend(self.build_menu_nodes(location, &ctx, 0));
        Self::sort_menu_nodes(&mut nodes);

        let entry_count = nodes.len();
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
        for node in &nodes {
            let base_group = context_group_parts(&node.group).0.to_string();
            if last_group
                .as_deref()
                .is_some_and(|prev| prev != base_group.as_str())
            {
                dropdown = dropdown.child(div().class("menu-sep"));
            }
            last_group = Some(base_group);
            dropdown = dropdown.child(self.render_menu_node(
                node,
                MenuOwner::Context(state.target.clone()),
                &state.submenus,
                cx,
            ));
        }
        Some(div().child(scrim).child(dropdown))
    }

    pub(crate) fn render_ext_view_menu_layer(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        let state = self.ext_view_menu.clone()?;
        if !self.ext_views.iter().any(|view| view.id == state.view_id) {
            self.ext_view_menu = None;
            return None;
        }
        let mut ctx = self.key_context();
        ctx.extra
            .insert("view".to_string(), serde_json::json!(state.view_id));
        let nodes: Vec<ContextMenuNode> = if let Some(root) = state.root_submenu.as_deref() {
            self.build_menu_nodes(root, &ctx, 0)
        } else {
            let all = self.build_menu_nodes("view/title", &ctx, 0);
            all.into_iter()
                .filter(|node| {
                    let base = context_group_parts(&node.group).0;
                    base != "navigation" && base != "inline"
                })
                .collect()
        };
        let menu_w = 250.0;
        let max_x = (self.geom.win_w - menu_w - 8.0).max(8.0);
        let max_y = (self.geom.win_h - (nodes.len() as f32 * 24.0 + 24.0)).max(8.0);
        let x = state.x.clamp(8.0, max_x);
        let y = state.y.clamp(8.0, max_y);
        let scrim = div().class("menu-scrim").on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.ext_view_menu = None;
                cx.notify();
            }),
        );
        let mut dropdown = div()
            .id("ext-view-menu")
            .class("menu-dropdown context-menu ext-view-menu")
            .left(px(x))
            .top(px(y));
        let mut last_group: Option<String> = None;
        for node in &nodes {
            let base_group = context_group_parts(&node.group).0.to_string();
            if last_group
                .as_deref()
                .is_some_and(|prev| prev != base_group.as_str())
            {
                dropdown = dropdown.child(div().class("menu-sep"));
            }
            last_group = Some(base_group);
            dropdown = dropdown
                .child(self.render_menu_node(node, MenuOwner::ExtView, &state.submenus, cx));
        }
        if nodes.is_empty() {
            dropdown = dropdown
                .child(div().class("menu-row menu-row-empty").child("No items"));
        }
        Some(div().child(scrim).child(dropdown))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---- validate_external_uri --------------------------------------------

    #[test]
    fn test_validate_external_uri_rejects_empty() {
        assert!(validate_external_uri("").is_err());
    }

    #[test]
    fn test_validate_external_uri_rejects_whitespace() {
        assert!(validate_external_uri(" http://example.com").is_err());
        assert!(validate_external_uri("http://example.com ").is_err());
        assert!(validate_external_uri("http://exam ple.com").is_err());
        assert!(validate_external_uri("\thttp://example.com").is_err());
        assert!(validate_external_uri("http://example.com\n").is_err());
    }

    #[test]
    fn test_validate_external_uri_rejects_control_chars() {
        assert!(validate_external_uri("http://exa\x00mple.com").is_err());
        assert!(validate_external_uri("http://exa\x1bple.com").is_err());
    }

    #[test]
    fn test_validate_external_uri_accepts_http() {
        assert!(validate_external_uri("http://example.com").is_ok());
        assert!(validate_external_uri("https://example.com").is_ok());
    }

    #[test]
    fn test_validate_external_uri_accepts_http_with_path() {
        let r = validate_external_uri("https://example.com/path/to/resource?q=1#frag");
        assert!(r.is_ok());
    }

    #[test]
    fn test_validate_external_uri_accepts_http_with_port() {
        assert!(validate_external_uri("http://example.com:8080/path").is_ok());
    }

    #[test]
    fn test_validate_external_uri_rejects_bad_port() {
        assert!(validate_external_uri("http://example.com:0/path").is_err());
        assert!(validate_external_uri("http://example.com:65536/path").is_err());
        assert!(validate_external_uri("http://example.com:abc/path").is_err());
        assert!(validate_external_uri("http://example.com:/path").is_err());
    }

    #[test]
    fn test_validate_external_uri_rejects_empty_host() {
        assert!(validate_external_uri("http:///path").is_err());
    }

    #[test]
    fn test_validate_external_uri_accepts_ipv6() {
        assert!(validate_external_uri("http://[::1]:8080/path").is_ok());
        assert!(validate_external_uri("http://[2001:db8::1]/path").is_ok());
    }

    #[test]
    fn test_validate_external_uri_accepts_mailto() {
        assert!(validate_external_uri("mailto:user@example.com").is_ok());
    }

    #[test]
    fn test_validate_external_uri_rejects_mailto_missing_at() {
        assert!(validate_external_uri("mailto:userexample.com").is_err());
    }

    #[test]
    fn test_validate_external_uri_rejects_file() {
        assert!(validate_external_uri("file:///etc/passwd").is_err());
    }

    #[test]
    fn test_validate_external_uri_rejects_unknown_scheme() {
        assert!(validate_external_uri("ftp://example.com").is_err());
    }

    #[test]
    fn test_validate_external_uri_rejects_no_scheme() {
        assert!(validate_external_uri("example.com").is_err());
    }

    #[test]
    fn test_validate_external_uri_invalid_host_labels() {
        assert!(validate_external_uri("http://-example.com").is_err());
        assert!(validate_external_uri("http://example-.com").is_err());
        assert!(validate_external_uri("http://example..com").is_err());
        assert!(validate_external_uri("http://.example.com").is_err());
        assert!(validate_external_uri("http://example.com.").is_err());
        assert!(validate_external_uri("http://./").is_err());
        assert!(validate_external_uri("http://../").is_err());
        assert!(validate_external_uri("http://.../").is_err());
        assert!(validate_external_uri("https://example.com:8080/").is_ok());
        assert!(validate_external_uri("http://127.0.0.1:8080/").is_ok());
    }

    // ---- lexical_normalize -------------------------------------------------

    #[test]
    fn test_lexical_normalize_simple() {
        assert_eq!(
            lexical_normalize(Path::new("/foo/bar")),
            Path::new("/foo/bar")
        );
    }

    #[test]
    fn test_lexical_normalize_dot() {
        assert_eq!(
            lexical_normalize(Path::new("/foo/./bar")),
            Path::new("/foo/bar")
        );
    }

    #[test]
    fn test_lexical_normalize_dotdot() {
        assert_eq!(
            lexical_normalize(Path::new("/foo/bar/../baz")),
            Path::new("/foo/baz")
        );
    }

    #[test]
    fn test_lexical_normalize_dotdot_above_root() {
        // Absolute path: .. above root should be clipped.
        assert_eq!(
            lexical_normalize(Path::new("/foo/../../bar")),
            Path::new("/bar")
        );
    }

    #[test]
    fn test_lexical_normalize_relative_dotdot() {
        // Relative path: .. above the starting point should be preserved.
        let result = lexical_normalize(Path::new("a/../../c"));
        assert_eq!(result, Path::new("../c"));
    }

    #[test]
    fn test_lexical_normalize_empty() {
        assert_eq!(lexical_normalize(Path::new("")), Path::new(""));
    }

    #[test]
    fn test_lexical_normalize_dot_only() {
        assert_eq!(lexical_normalize(Path::new(".")), Path::new(""));
    }

    // ---- resolve_workspace_edit_path containment (without filesystem) ------

    #[test]
    fn test_resolve_workspace_edit_path_relative() {
        let root = std::env::temp_dir().join(format!(
            "bucode-ext-resolve-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();

        let resolved = resolve_workspace_edit_path(Path::new("foo/bar"), &root).unwrap();
        assert_eq!(resolved, root.join("foo/bar"));

        let escaped = resolve_workspace_edit_path(Path::new("../outside"), &root);
        assert!(escaped.is_err(), "parent traversal must be rejected");
        let escaped_abs = resolve_workspace_edit_path(Path::new("/etc/passwd"), &root);
        assert!(escaped_abs.is_err(), "absolute path outside root must be rejected");
        let empty = resolve_workspace_edit_path(Path::new(""), &root);
        assert!(empty.is_err(), "empty path must be rejected");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Test that .. components cannot escape the workspace root.
    #[test]
    fn test_lexical_normalize_dotdot_escape_prevention() {
        // For a workspace at /workspace, a path like "../etc/passwd" after
        // join + lexical_normalize should NOT start with /workspace.
        let root = Path::new("/workspace");
        let joined = root.join("../etc/passwd");
        let normalized = lexical_normalize(&joined);
        assert!(!normalized.starts_with(root));
    }

    // ---- ext_retry_delay ---------------------------------------------------

    #[test]
    fn test_ext_retry_delay_first_attempt() {
        let d = ext_retry_delay(1);
        assert_eq!(d, Duration::from_millis(500));
    }

    #[test]
    fn test_ext_retry_delay_second_attempt() {
        let d = ext_retry_delay(2);
        assert_eq!(d, Duration::from_millis(1000));
    }

    #[test]
    fn test_ext_retry_delay_exponential() {
        let d = ext_retry_delay(7);
        // 500 * 2^6 = 32000, clamped to 30000
        assert_eq!(d, Duration::from_millis(30_000));
    }

    #[test]
    fn test_ext_retry_delay_capped() {
        let d = ext_retry_delay(100);
        assert_eq!(d, Duration::from_millis(30_000));
    }

    // ---- expand_snippet ----------------------------------------------------

    #[test]
    fn test_expand_snippet_plain() {
        assert_eq!(expand_snippet("hello"), "hello");
    }

    #[test]
    fn test_expand_snippet_tabstop() {
        assert_eq!(expand_snippet("$1"), "");
        assert_eq!(expand_snippet("${0}"), "");
    }

    #[test]
    fn test_expand_snippet_placeholder() {
        assert_eq!(expand_snippet("${1:default}"), "default");
    }

    #[test]
    fn test_expand_snippet_nested() {
        assert_eq!(expand_snippet("${1:${2:inner}}"), "inner");
    }

    #[test]
    fn test_expand_snippet_escape() {
        assert_eq!(expand_snippet("\\$1"), "$1");
        assert_eq!(expand_snippet("\\}"), "}");
    }

    // ---- when_mentions_key -------------------------------------------------

    #[test]
    fn test_when_mentions_key_matches_tokens() {
        assert!(when_mentions_key("demo.flagEnabled", "demo.flagEnabled"));
        assert!(when_mentions_key("!demo.flagEnabled", "demo.flagEnabled"));
        assert!(when_mentions_key(
            "editorTextFocus && demo.flagEnabled",
            "demo.flagEnabled"
        ));
        assert!(when_mentions_key(
            "demo.flagEnabled == true",
            "demo.flagEnabled"
        ));
        assert!(when_mentions_key("(foo||bar)&&baz", "foo"));
        assert!(when_mentions_key("(foo||bar)&&baz", "baz"));
        assert!(when_mentions_key("workspaceFolderCount >= 1", "workspaceFolderCount"));
        assert!(when_mentions_key("count < 10", "count"));
    }

    #[test]
    fn test_when_mentions_key_rejects_partial_or_quoted() {
        assert!(!when_mentions_key("demo.flagEnabledMore", "demo.flagEnabled"));
        assert!(!when_mentions_key(
            "demo.flagEnabled/extra",
            "demo.flagEnabled"
        ));
        assert!(!when_mentions_key(
            "editorTextFocus && resourceScheme == 'demo.flagEnabled'",
            "demo.flagEnabled"
        ));
        assert!(!when_mentions_key("", "demo.flagEnabled"));
        assert!(!when_mentions_key("demo.flagEnabled", ""));
    }

    // ---- extension discovery/rendering dedupe and sidebar restore ---------

    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static EXT_TEST_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn test_workbench(name: &str) -> (Workbench, PathBuf) {
        let n = EXT_TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let cfg = std::env::temp_dir().join(format!(
            "bucode-ext-ui-{name}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cfg);
        std::fs::create_dir_all(&cfg).unwrap();
        let wb = Workbench::new_with_config(None, Some(cfg.clone()));
        (wb, cfg)
    }

    fn view_fixture(id: &str, container: &str) -> ViewContribution {
        ViewContribution {
            id: id.to_string(),
            name: id.to_string(),
            container: container.to_string(),
            kind: "tree".to_string(),
            extension: Some("fixture".to_string()),
            ..Default::default()
        }
    }

    fn container_fixture(id: &str, title: &str) -> ViewContainerContribution {
        ViewContainerContribution {
            id: id.to_string(),
            title: title.to_string(),
            extension: Some("fixture".to_string()),
            ..Default::default()
        }
    }

    fn extension_fixture(
        id: &str,
        view_containers: Vec<ViewContainerContribution>,
        views: Vec<ViewContribution>,
    ) -> ExtensionInfo {
        ExtensionInfo {
            id: id.to_string(),
            name: id.to_string(),
            display_name: format!("Display {id}"),
            publisher: "fixture".to_string(),
            enabled: true,
            view_containers,
            views,
            ..Default::default()
        }
    }

    #[test]
    fn view_focus_events_reveal_container_locations_and_preserve_focus() {
        use crate::workbench::PanelTab;

        let n = EXT_TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let cfg = std::env::temp_dir().join(format!(
            "bucode-ext-focus-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cfg);
        std::fs::create_dir_all(&cfg).unwrap();

        let mut sidebar_container = container_fixture("acme.sidebar", "Acme Sidebar");
        sidebar_container.location = "activitybar".to_string();
        let mut panel_container = container_fixture("acme.panel", "Acme Panel");
        panel_container.location = "panel".to_string();
        let mut secondary_container = container_fixture("acme.secondary", "Acme Secondary");
        secondary_container.location = "secondarySidebar".to_string();
        let ext = extension_fixture(
            "acme.focus",
            vec![sidebar_container, panel_container, secondary_container],
            vec![
                view_fixture("acme.sidebarView", "acme.sidebar"),
                view_fixture("acme.panelView", "acme.panel"),
                view_fixture("acme.secondaryView", "acme.secondary"),
                view_fixture("acme.scmView", "scm"),
            ],
        );

        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(1280.0), px(800.0)),
                })),
                window_decorations: WindowDecorations::Client,
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(None, Some(cfg.clone())))
                })
                .unwrap();
            h.update(cx, |wb, _, cx| {
                wb.on_exthost_ready(vec![ext], Vec::new());
                wb.on_exthost_event(
                    ExtHostEvent::FocusView {
                        view_id: "acme.sidebarView".to_string(),
                        preserve_focus: false,
                    },
                    cx,
                );
                assert_eq!(wb.sidebar, SidebarView::ExtensionView);
                assert_eq!(wb.ext_sidebar_container, "acme.sidebar");
                assert!(wb.sidebar_visible);
                assert_eq!(wb.focus, FocusArea::Explorer);
                assert_eq!(
                    wb.key_context().focused_view.as_deref(),
                    Some("acme.sidebarView")
                );
                assert!(wb.key_context().eval("focusedView == acme.sidebarView"));

                // Leaving view focus clears focusedView without discarding
                // the remembered extension view.
                wb.focus = FocusArea::Editor;
                assert_eq!(wb.key_context().focused_view, None);
                assert!(wb.key_context().eval("!focusedView"));
                wb.on_exthost_event(
                    ExtHostEvent::FocusViewContainer {
                        container_id: "acme.panel".to_string(),
                        preserve_focus: true,
                    },
                    cx,
                );
                assert!(wb.panel_visible);
                assert_eq!(wb.panel_tab, PanelTab::Extension);
                assert_eq!(wb.ext_panel_container.as_deref(), Some("acme.panel"));
                assert_eq!(wb.focus, FocusArea::Editor);
                assert_eq!(wb.key_context().focused_view, None);

                wb.on_exthost_event(
                    ExtHostEvent::FocusView {
                        view_id: "acme.secondaryView".to_string(),
                        preserve_focus: false,
                    },
                    cx,
                );
                assert!(wb.chat_sidebar_visible);
                assert_eq!(wb.ext_secondary_container.as_deref(), Some("acme.secondary"));
                assert_eq!(wb.focus, FocusArea::Chat);
                assert_eq!(
                    wb.key_context().focused_view.as_deref(),
                    Some("acme.secondaryView")
                );

                wb.on_exthost_event(
                    ExtHostEvent::FocusView {
                        view_id: "acme.scmView".to_string(),
                        preserve_focus: false,
                    },
                    cx,
                );
                assert_eq!(wb.sidebar, SidebarView::SourceControl);
                assert!(wb.sidebar_visible);
                assert_eq!(
                    wb.key_context().focused_view.as_deref(),
                    Some("acme.scmView")
                );

                wb.on_exthost_event(
                    ExtHostEvent::FocusViewContainer {
                        container_id: "explorer".to_string(),
                        preserve_focus: false,
                    },
                    cx,
                );
                assert_eq!(wb.sidebar, SidebarView::Explorer);
                assert_eq!(
                    wb.key_context().focused_view.as_deref(),
                    Some("workbench.explorer.fileView")
                );
                wb.on_exthost_event(
                    ExtHostEvent::FocusViewContainer {
                        container_id: "debug".to_string(),
                        preserve_focus: false,
                    },
                    cx,
                );
                assert_eq!(wb.sidebar, SidebarView::Run);
                assert_eq!(
                    wb.key_context().focused_view.as_deref(),
                    Some("workbench.debug.welcome")
                );

                // Built-in viewlets map to their primary view IDs only while
                // the sidebar is visible and has focus.
                wb.sidebar = SidebarView::Search;
                wb.focus = FocusArea::Search;
                assert_eq!(
                    wb.key_context().focused_view.as_deref(),
                    Some("workbench.search")
                );
                wb.sidebar = SidebarView::SourceControl;
                wb.focus = FocusArea::ScmInput;
                assert_eq!(
                    wb.key_context().focused_view.as_deref(),
                    Some("workbench.scm")
                );
                wb.sidebar = SidebarView::Extensions;
                wb.focus = FocusArea::ExtensionsSearch;
                assert_eq!(
                    wb.key_context().focused_view.as_deref(),
                    Some("workbench.extensions.search")
                );
                wb.sidebar_visible = false;
                assert_eq!(wb.key_context().focused_view, None);
                wb.sidebar_visible = true;
                wb.focus = FocusArea::Editor;
                assert_eq!(wb.key_context().focused_view, None);
            })
            .unwrap();
        });

        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn contributed_container_icons_must_stay_inside_the_extension_root() {
        let base = std::env::temp_dir().join(format!(
            "bucode-container-icon-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("ext");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let valid_icon = root.join("icon.svg");
        let escaped_icon = outside.join("icon.svg");
        std::fs::write(&valid_icon, "<svg/>").unwrap();
        std::fs::write(&escaped_icon, "<svg/>").unwrap();

        let (mut wb, cfg) = test_workbench("container-icon");
        let mut valid = container_fixture("valid", "Valid");
        valid.icon = Some(valid_icon.clone());
        let mut escaped = container_fixture("escaped", "Escaped");
        escaped.icon = Some(escaped_icon);
        let mut ext = extension_fixture(
            "acme.icons",
            vec![valid, escaped],
            vec![
                view_fixture("acme.valid", "valid"),
                view_fixture("acme.escaped", "escaped"),
            ],
        );
        ext.path = root.clone();
        wb.on_exthost_ready(vec![ext], Vec::new());

        assert_eq!(wb.ext_view_containers.len(), 2);
        let valid = wb
            .ext_view_containers
            .iter()
            .find(|c| c.id == "valid")
            .unwrap();
        assert_eq!(
            valid.icon.as_deref(),
            Some(std::fs::canonicalize(&valid_icon).unwrap().as_path())
        );
        let escaped = wb
            .ext_view_containers
            .iter()
            .find(|c| c.id == "escaped")
            .unwrap();
        assert!(escaped.icon.is_none());

        drop(wb);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn duplicate_extensions_and_contributed_views_are_deduplicated() {
        let (mut wb, cfg) = test_workbench("dedupe");
        let mut first = extension_fixture(
            "Prisma.prisma",
            vec![container_fixture("prismaActivitybar", "Prisma")],
            vec![view_fixture("prisma.view", "prismaActivitybar")],
        );
        first.version = "2.0.0".to_string();
        let mut duplicate_id = extension_fixture(
            "prisma.prisma",
            vec![container_fixture("prismaActivitybar", "Prisma duplicate")],
            vec![view_fixture("prisma.duplicate", "prismaActivitybar")],
        );
        duplicate_id.version = "1.0.0".to_string();
        duplicate_id.display_name = "Duplicate".to_string();
        let insider = extension_fixture(
            "Prisma.prisma-insider",
            vec![container_fixture("prismaActivitybar", "Prisma Insider")],
            vec![
                view_fixture("prisma.view", "prismaActivitybar"),
                view_fixture("prisma.extra", "prismaActivitybar"),
            ],
        );

        wb.on_exthost_ready(vec![first, duplicate_id, insider], Vec::new());

        assert_eq!(wb.extensions.len(), 2);
        assert_eq!(wb.extensions[0].id, "Prisma.prisma");
        assert_eq!(wb.extensions[0].version, "2.0.0");
        assert_eq!(wb.extensions[0].display_name, "Display Prisma.prisma");
        assert_eq!(wb.extensions[1].id, "Prisma.prisma-insider");
        assert_eq!(wb.ext_view_containers.len(), 1);
        assert_eq!(wb.ext_view_containers[0].id, "prismaActivitybar");
        assert_eq!(wb.ext_view_containers[0].title, "Prisma");
        let view_ids: Vec<&str> = wb.ext_views.iter().map(|view| view.id.as_str()).collect();
        assert_eq!(view_ids, vec!["prisma.view", "prisma.extra"]);

        // Replacing on a second Ready must not append duplicates, and
        // case-variant ids inside one payload must collapse to the first.
        wb.on_exthost_ready(
            vec![
                extension_fixture(
                    "Acme.One",
                    vec![container_fixture("acme", "Acme")],
                    vec![view_fixture("acme.view", "acme")],
                ),
                extension_fixture(
                    "acme.one",
                    vec![container_fixture("acme", "Acme again")],
                    vec![view_fixture("acme.view", "acme")],
                ),
            ],
            Vec::new(),
        );
        assert_eq!(wb.extensions.len(), 1);
        assert_eq!(wb.extensions[0].id, "Acme.One");
        assert_eq!(wb.ext_view_containers.len(), 1);
        assert_eq!(wb.ext_views.len(), 1);

        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn restored_extension_view_without_container_falls_back_to_extensions() {
        let (mut wb, cfg) = test_workbench("restore-sidebar");
        let session = crate::model::session::SessionState {
            sidebar: Some("ExtensionView".to_string()),
            sidebar_visible: true,
            ..Default::default()
        };
        wb.restore_session(Some(&session));
        assert_eq!(wb.sidebar, SidebarView::ExtensionView);
        assert!(wb.ext_sidebar_container.is_empty());

        // Before the host is ready, a restored ExtensionView without a
        // container id falls back to Extensions instead of an empty custom view.
        wb.normalize_extension_sidebar_selection();
        assert_eq!(wb.sidebar, SidebarView::Extensions);

        // When Ready arrives, Python is the first contributed container; the
        // restored ExtensionView must not silently turn into Python's sidebar.
        wb.sidebar = SidebarView::ExtensionView;
        wb.ext_sidebar_container.clear();
        let python = extension_fixture(
            "ms-python.python",
            vec![container_fixture("python", "Python")],
            vec![view_fixture("python.environments", "python")],
        );
        let prisma = extension_fixture(
            "Prisma.prisma",
            vec![container_fixture("prismaActivitybar", "Prisma")],
            vec![view_fixture("prisma.view", "prismaActivitybar")],
        );
        wb.on_exthost_ready(vec![python.clone(), prisma.clone()], Vec::new());
        assert_eq!(wb.sidebar, SidebarView::Extensions);
        assert_eq!(wb.ext_sidebar_container, "python");

        // A valid custom container selection survives a later host Ready
        // instead of being cleared back to the first container.
        wb.sidebar = SidebarView::ExtensionView;
        wb.ext_sidebar_container = "prismaActivitybar".to_string();
        wb.on_exthost_ready(vec![python, prisma], Vec::new());
        assert_eq!(wb.sidebar, SidebarView::ExtensionView);
        assert_eq!(wb.ext_sidebar_container, "prismaActivitybar");

        // A stale container selection also falls back to Extensions.
        wb.ext_sidebar_container = "removed-container".to_string();
        wb.on_exthost_ready(
            vec![extension_fixture(
                "ms-python.python",
                vec![container_fixture("python", "Python")],
                vec![view_fixture("python.environments", "python")],
            )],
            Vec::new(),
        );
        assert_eq!(wb.sidebar, SidebarView::Extensions);
        assert_eq!(wb.ext_sidebar_container, "python");

        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn duplicate_extensions_render_once_in_extensions_view() {
        let n = EXT_TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let cfg = std::env::temp_dir().join(format!(
            "bucode-ext-render-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&cfg);
        std::fs::create_dir_all(&cfg).unwrap();
        let ext_a = extension_fixture("acme.alpha", Vec::new(), Vec::new());
        let ext_dup = extension_fixture("ACME.ALPHA", Vec::new(), Vec::new());
        let ext_b = extension_fixture("acme.beta", Vec::new(), Vec::new());

        Application::headless().run(|cx| {
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.0), px(0.0)),
                    size: size(px(1280.0), px(800.0)),
                })),
                window_decorations: WindowDecorations::Client,
                ..Default::default()
            };
            let h = cx
                .open_window(opts, |_, cx| {
                    cx.new(|_| Workbench::new_with_config(None, Some(cfg.clone())))
                })
                .unwrap();
            let w = h.id;
            h.update(cx, |wb, _, _| {
                wb.sidebar = SidebarView::Extensions;
                wb.sidebar_visible = true;
                wb.on_exthost_ready(vec![ext_a, ext_dup, ext_b], Vec::new());
            })
            .unwrap();
            for _ in 0..3 {
                cx.run_pending();
                cx.draw(w);
            }
            assert!(cx.element_bounds(w, "ext-row-0").is_some());
            assert!(cx.element_bounds(w, "ext-row-1").is_some());
            assert!(cx.element_bounds(w, "ext-row-2").is_none());
        });

        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn virtual_fs_rename_respects_ignore_if_exists_and_overwrite() {
        let root = std::env::temp_dir().join(format!(
            "bucode-ext-vfs-rename-{}-{}",
            std::process::id(),
            EXT_TEST_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("old.txt"), b"old").unwrap();
        std::fs::write(root.join("existing.txt"), b"existing").unwrap();

        let mut vfs = VirtualFs::new(root.clone());
        let old = root.join("old.txt");
        let existing = root.join("existing.txt");
        assert_eq!(
            vfs.rename_path(&old, &existing, false, true).unwrap(),
            (false, false)
        );
        assert!(vfs.rename_path(&old, &existing, false, false).is_err());
        assert_eq!(
            vfs.rename_path(&old, &existing, true, false).unwrap(),
            (true, true)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tree_items_and_webview_messages_are_bounded() {
        use crate::services::exthost::{ExtTreeCommand, ExtTreeItem};
        use serde_json::json;

        let items: Vec<ExtTreeItem> = (0..(MAX_EXT_TREE_ITEMS_PER_LEVEL + 50))
            .map(|i| ExtTreeItem {
                handle: format!("h{i}"),
                label: "x".repeat(MAX_EXT_TREE_STRING_BYTES * 2),
                description: Some("y".repeat(MAX_EXT_TREE_STRING_BYTES + 5)),
                tooltip: Some("z".repeat(MAX_EXT_TREE_STRING_BYTES * 4)),
                command: Some(ExtTreeCommand {
                    command: "cmd".to_string(),
                    title: "title".to_string(),
                    arguments: vec![json!("a".repeat(MAX_EXT_TREE_COMMAND_ARGS_BYTES))],
                }),
                ..Default::default()
            })
            .collect();
        let bounded = bound_ext_tree_items(items);
        assert_eq!(bounded.len(), MAX_EXT_TREE_ITEMS_PER_LEVEL);
        assert!(bounded[0].label.len() <= MAX_EXT_TREE_STRING_BYTES);
        assert!(
            bounded[0]
                .description
                .as_ref()
                .unwrap()
                .len()
                <= MAX_EXT_TREE_STRING_BYTES
        );
        assert!(
            bounded[0]
                .tooltip
                .as_ref()
                .unwrap()
                .len()
                <= MAX_EXT_TREE_STRING_BYTES
        );
        assert!(bounded[0]
            .command
            .as_ref()
            .unwrap()
            .arguments
            .is_empty());

        let mut history = Vec::new();
        let huge = json!({ "type": "pong", "data": "x".repeat(MAX_WEBVIEW_MESSAGE_BYTES * 2) });
        push_bounded_webview_history(&mut history, huge);
        assert_eq!(history.len(), 1);
        let stored = history[0].as_str().expect("oversized message replaced with preview");
        assert!(stored.len() <= MAX_WEBVIEW_MESSAGE_LOG_BYTES);
        assert!(stored.ends_with(WEBVIEW_LOG_MARKER));
        let log = bound_webview_message_log(&json!({ "data": "q".repeat(10_000) }));
        assert!(log.len() <= MAX_WEBVIEW_MESSAGE_LOG_BYTES);
        assert!(log.ends_with(WEBVIEW_LOG_MARKER));
    }

    #[test]
    fn tree_pruning_drops_old_handles_for_retained_and_removed_keys() {
        let mut state = super::super::ExtTreeViewState::default();
        let node = |handle: &str, key: &str| super::super::ExtTreeItemNode {
            handle: handle.to_string(),
            key: key.to_string(),
            label: key.to_string(),
            description: None,
            tooltip: None,
            icon: None,
            icon_path_ok: false,
            collapsible_state: 0,
            command: None,
            context_value: None,
            resource_uri: None,
        };
        let old = vec![node("old-keep", "keep"), node("old-gone", "gone")];
        for item in &old {
            state
                .handle_keys
                .insert(item.handle.clone(), item.key.clone());
        }
        state
            .children
            .insert("gone".to_string(), vec![node("old-child", "child")]);
        state
            .handle_keys
            .insert("old-child".to_string(), "child".to_string());
        state.expanded.insert("child".to_string());
        state
            .children
            .insert("keep".to_string(), vec![node("kept-child", "kept")]);
        state
            .handle_keys
            .insert("kept-child".to_string(), "kept".to_string());

        let new_keys: HashSet<String> = ["keep".to_string()].into_iter().collect();
        let new_handles: HashSet<String> = ["new-keep".to_string()].into_iter().collect();
        let mut visited = HashSet::new();
        prune_removed_tree_nodes(&mut state, &old, &new_keys, &new_handles, &mut visited);
        assert!(!state.handle_keys.contains_key("old-keep"));
        assert!(!state.handle_keys.contains_key("old-gone"));
        assert!(!state.handle_keys.contains_key("old-child"));
        assert!(!state.expanded.contains("child"));
        assert!(!state.children.contains_key("gone"));
        // A retained node keeps its cached subtree until its own refresh.
        assert!(state.children.contains_key("keep"));
        assert!(state.handle_keys.contains_key("kept-child"));
    }

    #[test]
    fn file_operation_rollback_restores_overwritten_deleted_and_renamed_content() {
        let root = std::env::temp_dir().join(format!(
            "bucode-ext-op-rollback-{}-{}",
            std::process::id(),
            EXT_TEST_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // Create with overwrite backs up and restores the original file.
        let create = root.join("create.txt");
        std::fs::write(&create, "original").unwrap();
        let op = ResolvedFileOp::Create {
            path: create.clone(),
            overwrite: true,
            ignore_if_exists: false,
        };
        let done = commit_file_operation(&op).unwrap();
        assert_eq!(std::fs::read_to_string(&create).unwrap(), "");
        done.rollback().unwrap();
        assert_eq!(std::fs::read_to_string(&create).unwrap(), "original");

        // Delete backs up and restores file and directory contents.
        let deleted = root.join("deleted.txt");
        let dir = root.join("deleted-dir");
        std::fs::write(&deleted, "keep me").unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("nested.txt"), "nested").unwrap();
        let op = ResolvedFileOp::Delete {
            path: deleted.clone(),
            recursive: false,
            ignore_if_not_exists: false,
        };
        let done = commit_file_operation(&op).unwrap();
        assert!(!deleted.exists());
        done.rollback().unwrap();
        assert_eq!(std::fs::read_to_string(&deleted).unwrap(), "keep me");
        let op = ResolvedFileOp::Delete {
            path: dir.clone(),
            recursive: true,
            ignore_if_not_exists: false,
        };
        let done = commit_file_operation(&op).unwrap();
        assert!(!dir.exists());
        done.rollback().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("nested.txt")).unwrap(),
            "nested"
        );

        // Rename over an existing destination restores both sides.
        let old = root.join("old.txt");
        let new = root.join("new.txt");
        std::fs::write(&old, "moved").unwrap();
        std::fs::write(&new, "destination").unwrap();
        let op = ResolvedFileOp::Rename {
            old_path: old.clone(),
            new_path: new.clone(),
            overwrite: true,
            ignore_if_exists: false,
        };
        let done = commit_file_operation(&op).unwrap();
        assert!(!old.exists());
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "moved");
        done.rollback().unwrap();
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "moved");
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "destination");

        // Finishing a committed delete removes the staging backup.
        let finish_target = root.join("finish.txt");
        std::fs::write(&finish_target, "gone").unwrap();
        let op = ResolvedFileOp::Delete {
            path: finish_target.clone(),
            recursive: false,
            ignore_if_not_exists: false,
        };
        let done = commit_file_operation(&op).unwrap();
        done.finish().unwrap();
        assert!(!finish_target.exists());
        let backups: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".bucode-backup-")
            })
            .collect();
        assert!(backups.is_empty(), "leftover backups: {backups:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_edit_paths_rebase_through_rename_and_reject_deleted_paths() {
        let effects = vec![
            FileOpEffect::Rename {
                old_path: PathBuf::from("/ws/old"),
                new_path: PathBuf::from("/ws/new"),
                replaced: false,
            },
            FileOpEffect::Delete {
                path: PathBuf::from("/ws/gone"),
                existed: true,
            },
        ];
        assert_eq!(
            rebase_path_through_effects(Path::new("/ws/old"), &effects),
            Some(PathBuf::from("/ws/new"))
        );
        assert_eq!(
            rebase_path_through_effects(Path::new("/ws/old/a.rs"), &effects),
            Some(PathBuf::from("/ws/new/a.rs"))
        );
        assert_eq!(
            rebase_path_through_effects(Path::new("/ws/other.rs"), &effects),
            Some(PathBuf::from("/ws/other.rs"))
        );
        assert_eq!(
            rebase_path_through_effects(Path::new("/ws/gone/a.rs"), &effects),
            None
        );
    }

    #[test]
    fn canonical_welcome_view_ids_follow_vscode_aliases() {
        assert_eq!(
            canonical_welcome_view_id("explorer"),
            "workbench.explorer.emptyView"
        );
        assert_eq!(
            canonical_welcome_view_id(" debug "),
            "workbench.debug.welcome"
        );
        assert_eq!(canonical_welcome_view_id("scm"), "workbench.scm");
        assert_eq!(
            canonical_welcome_view_id("testing"),
            "workbench.view.testing"
        );
        assert_eq!(canonical_welcome_view_id(" acme.view "), "acme.view");
        assert_eq!(canonical_welcome_view_id(""), "");
    }

    #[test]
    fn welcome_blocks_resolve_aliases_filter_when_and_skip_unrendered_surfaces() {
        use crate::services::exthost::ViewWelcomeContribution;

        let (mut wb, cfg) = test_workbench("welcome-blocks");
        let mut container = container_fixture("acme.side", "Acme Side");
        container.location = "activitybar".to_string();
        let welcome = |view: &str, contents: &str, when: Option<&str>| ViewWelcomeContribution {
            view: view.to_string(),
            contents: contents.to_string(),
            when: when.map(str::to_string),
            extension: Some("acme.welcome".to_string()),
        };
        let mut ext = extension_fixture(
            "acme.welcome",
            vec![container],
            vec![
                view_fixture("acme.sideView", "acme.side"),
                view_fixture("acme.remoteView", "remote"),
                view_fixture("acme.testView", "test"),
            ],
        );
        ext.view_welcomes = vec![
            welcome(
                "debug",
                "Debug ready",
                Some("demo.ready && !virtualWorkspace"),
            ),
            welcome(
                "workbench.debug.welcome",
                "Debug gated",
                Some("!demo.ready"),
            ),
            welcome(
                "debug",
                "Debug view context",
                Some("view == 'workbench.debug.welcome'"),
            ),
            welcome("testing", "Testing target", Some("shellExecutionSupported")),
            welcome("acme.sideView", "Side welcome", None),
            welcome("acme.remoteView", "Remote target", None),
            welcome("acme.testView", "Test container target", None),
        ];
        wb.on_exthost_ready(vec![ext], Vec::new());
        wb.ext_context_keys
            .insert("demo.ready".to_string(), json!(true));

        assert_eq!(
            wb.welcome_content_blocks("workbench.debug.welcome"),
            vec![
                ("acme.welcome".to_string(), "Debug ready".to_string()),
                (
                    "acme.welcome".to_string(),
                    "Debug view context".to_string()
                ),
            ]
        );
        assert!(wb.welcome_content_blocks("workbench.view.testing").is_empty());
        assert!(wb.welcome_content_blocks("acme.remoteView").is_empty());
        assert!(wb.welcome_content_blocks("acme.testView").is_empty());
        assert!(wb.welcome_content_blocks("unknown.view").is_empty());
        assert_eq!(
            wb.welcome_content_blocks("acme.sideView"),
            vec![(
                "acme.welcome".to_string(),
                "Side welcome".to_string()
            )]
        );

        wb.ext_context_keys
            .insert("demo.ready".to_string(), json!(false));
        assert_eq!(
            wb.welcome_content_blocks("workbench.debug.welcome"),
            vec![
                ("acme.welcome".to_string(), "Debug gated".to_string()),
                (
                    "acme.welcome".to_string(),
                    "Debug view context".to_string()
                ),
            ]
        );

        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn parse_view_command_decodes_json_array_args() {
        let (id, args) =
            parse_view_command("workbench.action.debug.selectandstart?%5B%22debugpy%22%5D")
                .expect("valid command");
        assert_eq!(id, "workbench.action.debug.selectandstart");
        assert_eq!(args, vec![json!("debugpy")]);

        let (id, args) =
            parse_view_command("workbench.action.openSettings?%5B%22%40lang%3Ago%20onSave%22%5D")
                .expect("valid command");
        assert_eq!(id, "workbench.action.openSettings");
        assert_eq!(args, vec![json!("@lang:go onSave")]);
    }

    #[test]
    fn parse_view_command_non_array_json_is_single_arg() {
        let (id, args) =
            parse_view_command("SonarLint.HelpAndFeedbackLinkClicked?%22connectedModeDocs%22")
                .expect("valid command");
        assert_eq!(id, "SonarLint.HelpAndFeedbackLinkClicked");
        assert_eq!(args, vec![json!("connectedModeDocs")]);

        let (id, args) = parse_view_command("ext.cmd?%7B%22key%22%3A1%7D").unwrap();
        assert_eq!(id, "ext.cmd");
        assert_eq!(args, vec![json!({ "key": 1 })]);
    }

    #[test]
    fn parse_view_command_plain_invalid_and_bounded_queries() {
        let (id, args) = parse_view_command("  workbench.action.closeFolder  ").unwrap();
        assert_eq!(id, "workbench.action.closeFolder");
        assert!(args.is_empty());

        // Invalid JSON keeps the command and simply drops arguments.
        let (id, args) = parse_view_command("ext.cmd?not-json").unwrap();
        assert_eq!(id, "ext.cmd");
        assert!(args.is_empty());

        assert!(parse_view_command("").is_none());
        assert!(parse_view_command("   ").is_none());
        assert!(parse_view_command("?%5B%5D").is_none());

        let huge = format!("ext.cmd?{}", "a".repeat(MAX_VIEW_COMMAND_BYTES + 1));
        assert!(parse_view_command(&huge).is_none());

        let many = serde_json::to_string(&vec![0; MAX_VIEW_COMMAND_ARGS + 5]).unwrap();
        let (_, args) = parse_view_command(&format!("ext.cmd?{many}")).unwrap();
        assert_eq!(args.len(), MAX_VIEW_COMMAND_ARGS);
    }

    #[test]
    fn welcome_line_command_segment_keeps_query() {
        let segments = parse_welcome_line(
            "[Show](command:workbench.action.debug.selectandstart?%5B%22debugpy%22%5D)",
        );
        assert_eq!(segments.len(), 1);
        match &segments[0] {
            WelcomeSegment::Command(label, command) => {
                assert_eq!(label, "Show");
                assert_eq!(
                    command,
                    "workbench.action.debug.selectandstart?%5B%22debugpy%22%5D"
                );
                let (id, args) = parse_view_command(command).unwrap();
                assert_eq!(id, "workbench.action.debug.selectandstart");
                assert_eq!(args, vec![json!("debugpy")]);
            }
            _ => panic!("expected command segment"),
        }
    }

    #[test]
    fn command_metadata_controls_palette_and_menus() {
        use crate::services::exthost::MenuContribution;
        use crate::workbench::PalettePayload;

        let (mut wb, cfg) = test_workbench("command-meta");
        let mut ext = extension_fixture("acme.meta", Vec::new(), Vec::new());
        ext.menus = vec![
            MenuContribution {
                location: "view/title".to_string(),
                command: "meta.visible".to_string(),
                group: Some("navigation@1".to_string()),
                extension: Some("acme.meta".to_string()),
                ..Default::default()
            },
            MenuContribution {
                location: "view/title".to_string(),
                command: "meta.disabled".to_string(),
                group: Some("navigation@2".to_string()),
                extension: Some("acme.meta".to_string()),
                ..Default::default()
            },
            MenuContribution {
                location: "view/title".to_string(),
                command: "meta.whenDisabled".to_string(),
                group: Some("navigation@3".to_string()),
                extension: Some("acme.meta".to_string()),
                ..Default::default()
            },
        ];
        let commands = vec![
            CommandContribution {
                command: "meta.visible".to_string(),
                title: "Format Thing".to_string(),
                category: Some("Cat".to_string()),
                short_title: Some("Fmt".to_string()),
                description: Some("Format the active selection thoroughly".to_string()),
                enablement: Some("!isWeb".to_string()),
                extension: Some("acme.meta".to_string()),
                ..Default::default()
            },
            CommandContribution {
                command: "meta.plain".to_string(),
                title: "Plain Extension Command".to_string(),
                extension: Some("acme.meta".to_string()),
                ..Default::default()
            },
            CommandContribution {
                command: "meta.disabled".to_string(),
                title: "Disabled Cmd".to_string(),
                enablement: Some("isWeb".to_string()),
                extension: Some("acme.meta".to_string()),
                ..Default::default()
            },
            CommandContribution {
                command: "meta.whenDisabled".to_string(),
                title: "When Disabled".to_string(),
                short_title: Some("When Off".to_string()),
                when: Some("isWeb".to_string()),
                extension: Some("acme.meta".to_string()),
                ..Default::default()
            },
        ];
        wb.on_exthost_ready(vec![ext], commands);

        let palette = wb.build_palette_items(PaletteMode::Command, "");
        let visible = palette
            .iter()
            .find(|item| {
                matches!(
                    &item.payload,
                    PalettePayload::ExtensionCommand(cmd) if cmd == "meta.visible"
                )
            })
            .expect("enabled extension command must appear in palette");
        assert_eq!(visible.label, "Cat: Format Thing");
        assert_eq!(visible.detail, "Format the active selection thoroughly");
        let plain = palette
            .iter()
            .find(|item| {
                matches!(
                    &item.payload,
                    PalettePayload::ExtensionCommand(cmd) if cmd == "meta.plain"
                )
            })
            .expect("extension command without description stays visible");
        assert_eq!(plain.detail, "extension");
        assert!(!palette.iter().any(|item| matches!(
            &item.payload,
            PalettePayload::ExtensionCommand(cmd)
                if cmd == "meta.disabled" || cmd == "meta.whenDisabled"
        )));

        // Description text is searchable without mis-highlighting label chars.
        let searched = wb.build_palette_items(PaletteMode::Command, "active selection");
        let by_desc = searched
            .iter()
            .find(|item| {
                matches!(
                    &item.payload,
                    PalettePayload::ExtensionCommand(cmd) if cmd == "meta.visible"
                )
            })
            .expect("description match must find command");
        assert!(by_desc.positions.is_empty());
        assert_eq!(by_desc.detail, "Format the active selection thoroughly");

        let ctx = wb.key_context();
        assert!(wb.extension_command_enabled("meta.visible", &ctx));
        assert!(!wb.extension_command_enabled("meta.disabled", &ctx));
        assert!(!wb.extension_command_enabled("meta.whenDisabled", &ctx));
        assert!(wb.extension_command_enabled("workbench.action.closeEditor", &ctx));

        let nodes = wb.build_menu_nodes("view/title", &ctx, 0);
        assert_eq!(nodes.len(), 3);
        let visible = nodes
            .iter()
            .find(|node| node.command == "meta.visible")
            .unwrap();
        assert_eq!(visible.label, "Format Thing");
        assert_eq!(visible.short_label.as_deref(), Some("Fmt"));
        assert!(visible.enabled);
        let disabled = nodes
            .iter()
            .find(|node| node.command == "meta.disabled")
            .unwrap();
        assert_eq!(disabled.label, "Disabled Cmd");
        assert!(!disabled.enabled);
        let when_off = nodes
            .iter()
            .find(|node| node.command == "meta.whenDisabled")
            .unwrap();
        assert_eq!(when_off.label, "When Disabled");
        assert_eq!(when_off.short_label.as_deref(), Some("When Off"));
        assert!(!when_off.enabled);

        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn menu_group_parts_follow_vscode_priority_parsing() {
        assert_eq!(context_group_parts("navigation@1"), ("navigation", 1.0));
        assert_eq!(
            context_group_parts("1_modification@-104"),
            ("1_modification", -104.0)
        );
        assert_eq!(context_group_parts("1_modification@1.5"), ("1_modification", 1.5));
        assert_eq!(context_group_parts("x@+1"), ("x", 1.0));
        assert_eq!(context_group_parts("x@a@2"), ("x@a", 2.0));
        assert_eq!(context_group_parts("@2"), ("@2", 0.0));
        assert_eq!(context_group_parts("x@"), ("x", 0.0));
        assert_eq!(context_group_parts("x@nope"), ("x", 0.0));
        assert_eq!(context_group_parts("x@Infinity"), ("x", 0.0));
        assert_eq!(context_group_parts("plain"), ("plain", 0.0));
        assert_eq!(context_group_parts(""), ("", 0.0));
    }

    #[test]
    fn ascii_menu_collation_matches_vscode_locale_order() {
        let mut values = vec![
            "apple", "a-b", "a_b", "@", "0", "a", "A", "aB", "Ab", "AA", "Aa", "aa",
            "aA", "z", "Z", "_x", "-x", "~x", "$x",
        ];
        values.sort_by(|a, b| ascii_collation_cmp(a, b));
        assert_eq!(
            values,
            vec![
                "_x", "-x", "@", "~x", "$x", "0", "a", "A", "a_b", "a-b", "aa", "aA",
                "Aa", "AA", "aB", "Ab", "apple", "z", "Z"
            ]
        );
    }

    #[test]
    fn menu_sort_orders_like_vscode() {
        let node = |command: &str, label: &str, short_label: Option<&str>, group: &str| {
            ContextMenuNode {
                command: command.to_string(),
                submenu: None,
                id_key: command.to_string(),
                label: label.to_string(),
                short_label: short_label.map(str::to_string),
                key: String::new(),
                icon: None,
                extension: None,
                group: group.to_string(),
                is_extension: false,
                enabled: true,
                alt: None,
                children: Vec::new(),
            }
        };
        let mut nodes = vec![
            node("empty_b", "B", None, ""),
            node("mod_high", "M", None, "1_modification@10"),
            node("nav_high", "Nav B", None, "navigation@10"),
            node("lower_group", "Lower Group", None, "a_group"),
            node("upper_group", "Upper Group", None, "Z_group"),
            node("mod_negative", "N", None, "1_modification@-1"),
            node("empty_a", "A", None, ""),
            node("nav_low", "Nav A", None, "navigation@-2.5"),
            node("mod_decimal", "D", None, "1_modification@1.5"),
            node("title_b", "beta", None, "2_ties@1"),
            node("title_a", "Alpha", None, "2_ties@1"),
            node(
                "same_first",
                "Same",
                Some("ZZZ Short"),
                "2_ties@2",
            ),
            node(
                "same_second",
                "Same",
                Some("AAA Short"),
                "2_ties@2",
            ),
            node("same_upper", "SAME", None, "2_ties@2"),
            node("underscore", "x", None, "_group@1"),
            node("dash", "x", None, "-group@1"),
        ];
        Workbench::sort_menu_nodes(&mut nodes);
        let order: Vec<&str> = nodes.iter().map(|node| node.command.as_str()).collect();
        assert_eq!(
            order,
            vec![
                "nav_low",
                "nav_high",
                "underscore",
                "dash",
                "mod_negative",
                "mod_decimal",
                "mod_high",
                "title_a",
                "title_b",
                "same_first",
                "same_second",
                "same_upper",
                "lower_group",
                "upper_group",
                "empty_a",
                "empty_b",
            ]
        );
    }

    #[test]
    fn menu_alt_actions_use_declared_command_metadata() {
        use crate::services::exthost::MenuContribution;

        let (mut wb, cfg) = test_workbench("menu-alt");
        let menu = |command: &str, alt: Option<&str>, group: &str| MenuContribution {
            location: "view/title".to_string(),
            command: command.to_string(),
            group: Some(group.to_string()),
            alt: alt.map(str::to_string),
            extension: Some("acme.alt".to_string()),
            ..Default::default()
        };
        let mut ext = extension_fixture("acme.alt", Vec::new(), Vec::new());
        ext.menus = vec![
            menu("alt.primary", Some("alt.secondary"), "navigation@1"),
            menu("alt.disabledAlt", Some("alt.off"), "navigation@2"),
            menu("alt.undeclaredAlt", Some("alt.missing"), "navigation@3"),
            menu("alt.plain", None, "navigation@4"),
            menu("alt.unknown", None, "navigation@5"),
        ];
        let command = |id: &str, title: &str, short: Option<&str>, enablement: Option<&str>| {
            CommandContribution {
                command: id.to_string(),
                title: title.to_string(),
                short_title: short.map(str::to_string),
                enablement: enablement.map(str::to_string),
                extension: Some("acme.alt".to_string()),
                ..Default::default()
            }
        };
        let commands = vec![
            command("alt.primary", "Primary Full", Some("Primary Short"), None),
            command("alt.secondary", "Alt Full", Some("Alt Short"), None),
            command("alt.disabledAlt", "Disabled Alt Primary", None, None),
            command("alt.off", "Alt Off", Some("Off Short"), Some("isWeb")),
            command("alt.plain", "Plain Full", None, None),
        ];
        wb.on_exthost_ready(vec![ext], commands);
        let ctx = wb.key_context();
        let nodes = wb.build_menu_nodes("view/title", &ctx, 0);
        let node = |command: &str| {
            nodes
                .iter()
                .find(|node| node.command == command)
                .expect("menu node")
        };

        let primary = node("alt.primary");
        assert_eq!(primary.label, "Primary Full");
        assert_eq!(primary.short_label.as_deref(), Some("Primary Short"));
        assert_eq!(primary.display_label(false), "Primary Full");
        assert_eq!(primary.display_label(true), "Primary Short");
        let alt = primary.alt.as_ref().expect("declared alt action");
        assert_eq!(alt.command, "alt.secondary");
        assert_eq!(alt.label, "Alt Full");
        assert_eq!(alt.short_label.as_deref(), Some("Alt Short"));
        assert_eq!(alt.display_label(false), "Alt Full");
        assert_eq!(alt.display_label(true), "Alt Short");
        assert!(alt.enabled);
        assert_eq!(
            primary.alt_tooltip(false).as_deref(),
            Some("Primary Full\n[Alt] Alt Full")
        );
        assert_eq!(
            primary.alt_tooltip(true).as_deref(),
            Some("Primary Short\n[Alt] Alt Short")
        );

        let disabled_alt = node("alt.disabledAlt");
        let alt = disabled_alt.alt.as_ref().expect("disabled alt exists");
        assert!(!alt.enabled);
        assert!(disabled_alt.alt_tooltip(false).is_none());

        assert!(node("alt.undeclaredAlt").alt.is_none());
        let plain = node("alt.plain");
        assert_eq!(plain.label, "Plain Full");
        assert!(plain.short_label.is_none());
        assert_eq!(plain.display_label(true), "Plain Full");
        assert!(plain.alt.is_none());
        let unknown = node("alt.unknown");
        assert_eq!(unknown.label, "alt.unknown");
        assert!(unknown.short_label.is_none());

        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn extension_views_hide_default_hidden_and_collapse_builtin_and_collapsed_views() {
        let (mut wb, cfg) = test_workbench("view-visibility");
        let mut visible = view_fixture("acme.visible", "acme.container");
        visible.visibility = Some("visible".into());
        visible.contextual_title = Some("Visible Context".into());
        visible.initial_size = Some(2.0);
        visible.group = Some("details@1".into());
        visible.remote_name = Some(crate::services::exthost::ViewRemoteName::One(
            "ssh-remote".into(),
        ));
        visible.accessibility_help_content = Some("Visible help".into());
        let mut hidden = view_fixture("acme.hidden", "acme.container");
        hidden.visibility = Some("hidden".into());
        let mut collapsed = view_fixture("acme.collapsed", "acme.container");
        collapsed.visibility = Some("collapsed".into());
        let mut hidden_only = view_fixture("acme.hiddenOnlyView", "acme.hiddenOnly");
        hidden_only.visibility = Some("hidden".into());
        let explorer = view_fixture("acme.explorerView", "explorer");
        let scm = view_fixture("acme.scmView", "scm");
        let debug = view_fixture("acme.debugView", "debug");
        let ext = extension_fixture(
            "acme.visibility",
            vec![
                container_fixture("acme.container", "Acme"),
                container_fixture("acme.hiddenOnly", "Hidden Only"),
            ],
            vec![
                visible,
                hidden,
                collapsed,
                hidden_only,
                explorer,
                scm,
                debug,
            ],
        );
        wb.on_exthost_ready(vec![ext], Vec::new());

        let ids: Vec<&str> = wb.ext_views.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "acme.visible",
                "acme.collapsed",
                "acme.explorerView",
                "acme.scmView",
                "acme.debugView",
            ]
        );
        // A container with only hidden views is not exposed.
        assert_eq!(wb.ext_view_containers.len(), 1);
        assert_eq!(wb.ext_view_containers[0].id, "acme.container");

        let visible = wb
            .ext_views
            .iter()
            .find(|view| view.id == "acme.visible")
            .unwrap();
        assert_eq!(visible.contextual_title.as_deref(), Some("Visible Context"));
        assert_eq!(visible.initial_size, Some(2.0));
        assert_eq!(visible.group.as_deref(), Some("details@1"));
        assert_eq!(
            visible.remote_name,
            Some(crate::services::exthost::ViewRemoteName::One(
                "ssh-remote".into()
            ))
        );
        assert_eq!(
            visible.accessibility_help_content.as_deref(),
            Some("Visible help")
        );
        assert!(!Workbench::ext_view_initial_collapsed(visible));
        assert!(Workbench::ext_view_initial_collapsed(
            wb.ext_views
                .iter()
                .find(|view| view.id == "acme.collapsed")
                .unwrap()
        ));
        for id in ["acme.explorerView", "acme.scmView", "acme.debugView"] {
            let view = wb.ext_views.iter().find(|view| view.id == id).unwrap();
            assert!(Workbench::ext_view_initial_collapsed(view));
        }

        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn open_with_view_type_forces_text_editor_and_rejects_unknown_editor() {
        let (mut wb, cfg) = test_workbench("view-type");
        let file = cfg.join("sample.drawio");
        std::fs::write(&file, "<mxfile/>").unwrap();
        let mut ext = extension_fixture("acme.custom", Vec::new(), Vec::new());
        ext.custom_editors = vec![CustomEditorContribution {
            view_type: "acme.drawio".to_string(),
            display_name: "Draw.io".to_string(),
            selectors: vec![CustomEditorSelector {
                filename_pattern: Some("*.drawio".to_string()),
                ..Default::default()
            }],
            priority: Some("default".to_string()),
            extension: Some("acme.custom".to_string()),
        }];
        wb.on_exthost_ready(vec![ext], Vec::new());
        assert!(wb.custom_editor_for_path(&file).is_some());
        assert!(wb.custom_editor_by_view_type(" acme.drawio ").is_some());
        assert!(wb.custom_editor_by_view_type("acme.missing").is_none());

        // `"default"` from vscode.openWith bypasses the default custom-editor
        // association and opens the built-in text editor.
        assert!(wb.load_file_with_view_type(&file, Some("default")));
        assert!(wb.active.is_some());
        assert_eq!(wb.active_webview, None);

        // An explicit unknown custom editor must not silently fall back to the
        // text editor and must leave the open document set unchanged.
        let docs_before = wb.docs.len();
        assert!(!wb.load_file_with_view_type(&file, Some("acme.missing")));
        assert_eq!(wb.docs.len(), docs_before);
        assert!(
            wb.status_message
                .as_deref()
                .unwrap_or("")
                .contains("is not available")
        );

        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    fn custom_editor_fixture(
        view_type: &str,
        display_name: &str,
        pattern: &str,
        priority: Option<&str>,
    ) -> CustomEditorContribution {
        CustomEditorContribution {
            view_type: view_type.to_string(),
            display_name: display_name.to_string(),
            selectors: vec![CustomEditorSelector {
                filename_pattern: Some(pattern.to_string()),
                ..Default::default()
            }],
            priority: priority.map(str::to_string),
            extension: None,
        }
    }

    #[test]
    fn custom_editor_priority_picker_order_and_metadata() {
        let (mut wb, cfg) = test_workbench("editor-priority");
        let file = cfg.join("archive.tar.gz");
        std::fs::write(&file, "data").unwrap();

        let mut generic = extension_fixture("acme.generic", Vec::new(), Vec::new());
        generic.display_name = "Generic Provider".to_string();
        generic.custom_editors = vec![custom_editor_fixture(
            "acme.generic",
            "Generic",
            "*.gz",
            Some("default"),
        )];
        let mut specific = extension_fixture("acme.specific", Vec::new(), Vec::new());
        specific.display_name = String::new();
        specific.custom_editors = vec![custom_editor_fixture(
            "acme.specific",
            "",
            "*.tar.gz",
            Some("builtin"),
        )];
        let mut unknown = extension_fixture("acme.unknown", Vec::new(), Vec::new());
        unknown.display_name = "Unknown Provider".to_string();
        unknown.custom_editors = vec![custom_editor_fixture(
            "acme.unknown",
            "Unknown",
            "*.gz",
            Some("bogus"),
        )];
        let mut option = extension_fixture("acme.option", Vec::new(), Vec::new());
        option.display_name = "Option Provider".to_string();
        option.custom_editors = vec![custom_editor_fixture(
            "acme.option",
            "Option",
            "*.gz",
            Some("option"),
        )];
        let mut explicit = extension_fixture("acme.explicit", Vec::new(), Vec::new());
        explicit.display_name = "Explicit Provider".to_string();
        explicit.custom_editors = vec![custom_editor_fixture(
            "acme.explicit",
            "Explicit",
            "*.gz",
            Some("explicit"),
        )];
        wb.on_exthost_ready(
            vec![generic, specific, unknown, option, explicit],
            Vec::new(),
        );

        // Longer matching glob wins among equal-priority default editors, and
        // unknown/`builtin` priorities resolve to the default rank.
        assert_eq!(
            wb.custom_editor_for_path(&file).unwrap().view_type,
            "acme.specific"
        );
        assert_eq!(
            wb.available_editor_ids_for_path(&file),
            "acme.specific,acme.generic,acme.unknown,default,acme.option,acme.explicit"
        );
        let (default_id, entries) = wb.reopen_with_picker_entries(&file);
        assert_eq!(default_id, "acme.specific");
        let rows: Vec<(&str, &str, &str)> = entries
            .iter()
            .map(|entry| {
                (
                    entry.view_type.as_str(),
                    entry.label.as_str(),
                    entry.provider.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("default", "Text Editor", "Built-in"),
                ("acme.specific", "acme.specific", "acme.specific"),
                ("acme.generic", "Generic", "Generic Provider"),
                ("acme.unknown", "Unknown", "Unknown Provider"),
                ("acme.option", "Option", "Option Provider"),
                ("acme.explicit", "Explicit", "Explicit Provider"),
            ]
        );

        // Equal priority and glob length preserve registration order.
        let gz = cfg.join("other.gz");
        std::fs::write(&gz, "data").unwrap();
        assert_eq!(
            wb.custom_editor_for_path(&gz).unwrap().view_type,
            "acme.generic"
        );

        // Option/explicit editors are picker-only and never the default.
        let mut opt_only = extension_fixture("acme.opt", Vec::new(), Vec::new());
        opt_only.custom_editors = vec![custom_editor_fixture(
            "acme.opt",
            "Opt Only",
            "*.opt",
            Some("option"),
        )];
        wb.on_exthost_ready(vec![opt_only], Vec::new());
        let opt_file = cfg.join("note.opt");
        std::fs::write(&opt_file, "data").unwrap();
        assert!(wb.custom_editor_for_path(&opt_file).is_none());
        assert_eq!(wb.available_editor_ids_for_path(&opt_file), "default,acme.opt");
        let (default_id, entries) = wb.reopen_with_picker_entries(&opt_file);
        assert_eq!(default_id, "default");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].view_type, "default");
        assert_eq!(entries[1].view_type, "acme.opt");

        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn custom_editor_dedupe_and_extension_availability() {
        let (mut wb, cfg) = test_workbench("editor-dedupe");
        let foo = cfg.join("sample.foo");
        let bar = cfg.join("sample.bar");
        std::fs::write(&foo, "foo").unwrap();
        std::fs::write(&bar, "bar").unwrap();

        // Disabled extensions do not claim a viewType.
        let mut disabled = extension_fixture("acme.disabled", Vec::new(), Vec::new());
        disabled.enabled = false;
        disabled.custom_editors = vec![custom_editor_fixture(
            "acme.dup",
            "Disabled",
            "*.foo",
            Some("default"),
        )];
        let mut enabled = extension_fixture("acme.enabled", Vec::new(), Vec::new());
        enabled.custom_editors = vec![custom_editor_fixture(
            "acme.dup",
            "Enabled",
            "*.foo",
            Some("option"),
        )];
        wb.on_exthost_ready(vec![disabled, enabled], Vec::new());
        assert!(wb.custom_editor_for_path(&foo).is_none());
        assert_eq!(wb.available_editor_ids_for_path(&foo), "default,acme.dup");
        let (default_id, entries) = wb.reopen_with_picker_entries(&foo);
        assert_eq!(default_id, "default");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].label, "Enabled");
        assert_eq!(entries[1].provider, "Display acme.enabled");

        // First registration wins the viewType even when its selector does
        // not match the resource, so the later contribution is ignored.
        let mut first = extension_fixture("acme.first", Vec::new(), Vec::new());
        first.custom_editors = vec![custom_editor_fixture(
            "acme.shared",
            "First",
            "*.bar",
            Some("default"),
        )];
        let mut second = extension_fixture("acme.second", Vec::new(), Vec::new());
        second.custom_editors = vec![custom_editor_fixture(
            "acme.shared",
            "Second",
            "*.foo",
            Some("default"),
        )];
        wb.on_exthost_ready(vec![first, second], Vec::new());
        assert!(wb.custom_editor_for_path(&foo).is_none());
        assert_eq!(wb.available_editor_ids_for_path(&foo), "default");
        assert_eq!(
            wb.custom_editor_for_path(&bar).unwrap().view_type,
            "acme.shared"
        );

        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn reopen_with_context_key_cache_and_palette_gating() {
        let (mut wb, cfg) = test_workbench("reopen-with");
        let file = cfg.join("sample.foo");
        std::fs::write(&file, "data").unwrap();
        let mut ext = extension_fixture("acme.foo", Vec::new(), Vec::new());
        ext.custom_editors = vec![custom_editor_fixture(
            "acme.foo",
            "Foo Editor",
            "*.foo",
            Some("default"),
        )];
        wb.on_exthost_ready(vec![ext.clone()], Vec::new());

        // No active file: the key is empty, so the command is hidden.
        let ctx = wb.key_context();
        assert_eq!(ctx.active_editor_available_editor_ids, "");
        assert!(!ctx.eval("activeEditorAvailableEditorIds"));
        assert!(!wb.command_palette_visible_for("file.reopen_with", None, &ctx));
        assert!(!wb.open_reopen_with_picker());

        // An active text file always exposes the built-in text editor id.
        wb.load_file(&file);
        assert!(wb.active.is_some());
        let ctx = wb.key_context();
        assert_eq!(ctx.active_editor_available_editor_ids, "acme.foo,default");
        assert!(ctx.eval("activeEditorAvailableEditorIds"));
        assert!(wb.command_palette_visible_for("file.reopen_with", None, &ctx));
        assert_eq!(
            wb.cached_available_editor_ids_for_path(&file),
            "acme.foo,default"
        );

        // Extension readiness invalidates the cached availability.
        let mut more = extension_fixture("acme.more", Vec::new(), Vec::new());
        more.display_name = "More Provider".to_string();
        more.custom_editors = vec![custom_editor_fixture(
            "acme.option",
            "Option",
            "*.foo",
            Some("option"),
        )];
        wb.on_exthost_ready(vec![ext, more], Vec::new());
        assert_eq!(
            wb.cached_available_editor_ids_for_path(&file),
            "acme.foo,default,acme.option"
        );

        // Untitled buffers cannot switch view types.
        wb.new_untitled();
        let ctx = wb.key_context();
        assert_eq!(ctx.active_editor_available_editor_ids, "");
        assert!(!wb.command_palette_visible_for("file.reopen_with", None, &ctx));

        // Settings and keybindings panes also hide the command.
        wb.load_file(&file);
        wb.settings_open = true;
        assert_eq!(wb.key_context().active_editor_available_editor_ids, "");
        assert!(!wb.command_palette_visible_for(
            "file.reopen_with",
            None,
            &wb.key_context()
        ));
        wb.settings_open = false;
        wb.keybindings_open = true;
        assert_eq!(wb.key_context().active_editor_available_editor_ids, "");
        wb.keybindings_open = false;

        // Regular webviews have no backing resource.
        let regular_panel = crate::workbench::ExtWebviewPanel {
            id: "webview-regular".to_string(),
            view_type: "acme.regular".to_string(),
            title: "Regular".to_string(),
            ..Default::default()
        };
        wb.ext_webviews
            .insert("webview-regular".to_string(), regular_panel.clone());
        wb.active_webview = Some("webview-regular".to_string());
        assert_eq!(wb.key_context().active_editor_available_editor_ids, "");
        assert_eq!(
            wb.key_context_for_webview_panel(&regular_panel)
                .active_editor_available_editor_ids,
            ""
        );
        assert!(wb.active_editor_target().is_none());
        assert!(!wb.open_reopen_with_picker());

        // Custom editor panels expose their backing file and mark the active
        // editor in the Reopen With picker.
        let custom_panel = crate::workbench::ExtWebviewPanel {
            id: "custom".to_string(),
            view_type: "acme.foo".to_string(),
            title: "sample.foo".to_string(),
            resource_path: Some(file.clone()),
            ..Default::default()
        };
        wb.ext_webviews
            .insert("custom".to_string(), custom_panel.clone());
        wb.active_webview = Some("custom".to_string());
        assert_eq!(
            wb.key_context().active_editor_available_editor_ids,
            "acme.foo,default,acme.option"
        );
        assert_eq!(
            wb.key_context_for_webview_panel(&custom_panel)
                .active_editor_available_editor_ids,
            "acme.foo,default,acme.option"
        );
        assert_eq!(
            wb.active_editor_target(),
            Some((file.clone(), "acme.foo".to_string()))
        );
        assert!(wb.open_reopen_with_picker());
        {
            let Overlay::Palette(state) = &wb.overlay else {
                panic!("expected palette");
            };
            assert_eq!(state.mode, PaletteMode::ReopenWith);
            assert_eq!(state.items.len(), 3);
            assert_eq!(state.items[0].label, "Text Editor");
            assert_eq!(state.items[0].detail, "Built-in");
            assert_eq!(state.items[1].label, "Foo Editor");
            assert_eq!(
                state.items[1].detail,
                "Active and Default · Display acme.foo"
            );
            match &state.items[1].payload {
                crate::workbench::PalettePayload::ReopenWith { path, view_type } => {
                    assert_eq!(path, &file);
                    assert_eq!(view_type, "acme.foo");
                }
                other => panic!("unexpected payload {other:?}"),
            }
            assert_eq!(state.items[2].label, "Option");
            assert_eq!(state.items[2].detail, "More Provider");
        }
        let filtered = wb.build_palette_items(PaletteMode::ReopenWith, "foo");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].label, "Foo Editor");
        assert!(matches!(
            &filtered[0].payload,
            crate::workbench::PalettePayload::ReopenWith { view_type, .. }
                if view_type == "acme.foo"
        ));

        // Text editor active: statuses switch to Active/Default.
        wb.active_webview = None;
        assert!(wb.open_reopen_with_picker());
        {
            let Overlay::Palette(state) = &wb.overlay else {
                panic!("expected palette");
            };
            assert_eq!(state.items[0].detail, "Active · Built-in");
            assert_eq!(
                state.items[1].detail,
                "Default · Display acme.foo"
            );
        }
        // Opening another palette mode clears the Reopen With target.
        wb.open_palette(PaletteMode::Command);
        assert!(wb.reopen_with_path.is_none());
        assert!(wb
            .build_palette_items(PaletteMode::Command, "reopen")
            .iter()
            .any(|item| matches!(
                &item.payload,
                crate::workbench::PalettePayload::Command("file.reopen_with")
            )));

        // Teardown invalidates the cache; the text editor remains available.
        wb.teardown_extension_runtime();
        assert!(wb.extensions.is_empty());
        assert_eq!(wb.cached_available_editor_ids_for_path(&file), "default");

        drop(wb);
        let _ = std::fs::remove_dir_all(&cfg);
    }

    #[test]
    fn chat_edit_payload_checks_base_versions_and_groups_undo_once() {
        let base = std::env::temp_dir().join(format!(
            "bucode-ext-chat-edit-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let outside = base.join("outside.txt");
        std::fs::write(root.join("demo.txt"), "hello\n").unwrap();
        std::fs::write(&outside, "outside\n").unwrap();
        let cfg = base.join("config");
        let root = root.canonicalize().unwrap();
        let file = root.join("demo.txt");
        let mut wb = Workbench::new_with_config(Some(&root), Some(cfg));
        wb.load_file(&file);
        let key = canonical_path_key(&file);
        let version = wb.docs[0].doc.version;
        let edit = ExtWorkspaceTextEdit {
            path: file.clone(),
            start: ExtPosition::new(0, 0),
            end: ExtPosition::new(0, 5),
            text: "HELLO".to_string(),
        };

        assert!(wb.apply_chat_edit_payload(&[], &[], &[]).is_err());
        wb.apply_chat_edit_payload(&[edit.clone()], &[], &[(key.clone(), version)])
            .unwrap();
        assert_eq!(wb.docs[0].doc.text(), "HELLO\n");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello\n");
        assert!(wb.docs[0].doc.undo());
        assert_eq!(wb.docs[0].doc.text(), "hello\n");

        let stale = wb
            .apply_chat_edit_payload(
                &[edit.clone()],
                &[],
                &[(key.clone(), version.wrapping_add(1))],
            )
            .unwrap_err();
        assert!(stale.contains("stale"), "unexpected error: {stale}");
        assert_eq!(wb.docs[0].doc.text(), "hello\n");

        let outside_edit = ExtWorkspaceTextEdit {
            path: outside.clone(),
            start: ExtPosition::new(0, 0),
            end: ExtPosition::new(0, 0),
            text: "x".to_string(),
        };
        let escaped = wb
            .apply_chat_edit_payload(&[outside_edit], &[], &[])
            .unwrap_err();
        assert!(
            escaped.contains("escapes workspace"),
            "unexpected error: {escaped}"
        );
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");

        wb.docs.clear();
        wb.active = None;
        let closed = wb
            .apply_chat_edit_payload(&[edit], &[], &[(key, version)])
            .unwrap_err();
        assert!(closed.contains("no longer open"), "unexpected error: {closed}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
