//! Standalone audit tool for installed VS Code extensions.
//!
//! Scans extension manifests statically and (unless `--list-only`) runs them
//! through bucode's real Bun extension host with a temporary workspace,
//! storage, and script cache. The tool only triggers startup,
//! `workspaceContains:`, and `onLanguage:` activation; it never executes
//! extension-contributed commands or mutates the user's configuration.
//!
//! Usage:
//!   ext-audit [--extensions-dir <dir>]... [--workspace <dir>] [--out <json>]
//!             [--markdown <md>] [--timeout <secs>] [--only <substring>]...
//!             [--list-only] [--headless] [--json] [--keep-temp] [--verbose]
//!
//! Defaults:
//!   extensions dirs: `vscode_extensions_dirs()` (includes ~/.vscode/extensions)
//!   out JSON:        /tmp/opencode/ext-audit.json
//!   out Markdown:    derived from --out (default /tmp/opencode/ext-audit.md)
//!   timeout:         60 seconds observation/ready budget

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bucode::services::exthost::{
    ActiveEditorSnapshot, CommandContribution, ExtHostEvent, ExtHostMessage, ExtensionHost,
    ExtensionHostOptions, ExtensionInfo, vscode_extensions_dirs,
};
use serde::Serialize;
use serde_json::{Value, json};

const DEFAULT_OUT: &str = "/tmp/opencode/ext-audit.json";
const DEFAULT_MARKDOWN: &str = "/tmp/opencode/ext-audit.md";
const DEFAULT_TIMEOUT_SECS: u64 = 60;
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);
const EARLY_SETTLE: Duration = Duration::from_millis(900);
const MIN_OBSERVATION_AFTER_READY: Duration = Duration::from_millis(1200);
const MAX_LOG_LINE: usize = 4000;
const MAX_EXCERPT_LINES_PER_EXT: usize = 24;
const MAX_GLOBAL_LOG_LINES: usize = 600;
const MAX_GLOBAL_NOTIFICATIONS: usize = 2000;
const MAX_GLOBAL_PROMPTS: usize = 500;
const MAX_OUTPUT_SAMPLE: usize = 800;

const USAGE: &str = "\
ext-audit — audit installed VS Code extensions in bucode's extension host

USAGE:
    ext-audit [OPTIONS]

OPTIONS:
    --extensions-dir <DIR>   Extension root to scan (repeatable). Default: all
                             existing dirs from vscode_extensions_dirs()
    --workspace <DIR>        Workspace exposed to extensions. Default: a fresh
                             temporary workspace with polyglot fixtures
    --out <FILE>             JSON report path [default: /tmp/opencode/ext-audit.json]
    --markdown <FILE>        Markdown report path [default: derived from --out]
    --timeout <SECONDS>      Host ready/observation timeout [default: 60]
    --only <SUBSTRING>       Audit only extensions matching substring (repeatable,
                             case-insensitive id/name/folder/path)
    --list-only              Static manifest inventory only; do not spawn host
    --headless               Run host with workbench=false (menu-filter comparison)
    --json                   Print the JSON report to stdout
    --keep-temp              Keep temporary cache/storage/workspace directory
    --verbose, -v            Verbose progress on stderr
    --help, -h               Show this help
";

#[derive(Clone, Debug)]
struct Args {
    extensions_dirs: Vec<PathBuf>,
    workspace: Option<PathBuf>,
    out: PathBuf,
    markdown: PathBuf,
    timeout_secs: u64,
    only: Vec<String>,
    list_only: bool,
    headless: bool,
    json: bool,
    keep_temp: bool,
    verbose: bool,
}

fn print_usage() {
    print!("{USAGE}");
}

fn usage_error(message: &str) -> ! {
    eprintln!("ext-audit: {message}");
    eprintln!("Try 'ext-audit --help' for usage.");
    std::process::exit(2);
}

fn parse_args() -> Args {
    let mut raw: Vec<String> = Vec::new();
    for arg in std::env::args().skip(1) {
        let known_value_flag = [
            "--extensions-dir",
            "--workspace",
            "--out",
            "--markdown",
            "--md",
            "--timeout",
            "--only",
        ]
        .iter()
        .any(|flag| arg.starts_with(&format!("{flag}=")));
        if known_value_flag {
            if let Some((flag, value)) = arg.split_once('=') {
                raw.push(flag.to_string());
                raw.push(value.to_string());
                continue;
            }
        }
        raw.push(arg);
    }

    let mut args = Args {
        extensions_dirs: Vec::new(),
        workspace: None,
        out: PathBuf::from(DEFAULT_OUT),
        markdown: PathBuf::from(DEFAULT_MARKDOWN),
        timeout_secs: DEFAULT_TIMEOUT_SECS,
        only: Vec::new(),
        list_only: false,
        headless: false,
        json: false,
        keep_temp: false,
        verbose: false,
    };
    let mut markdown_explicit = false;

    let mut it = raw.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                print_usage();
                std::process::exit(0);
            }
            "--extensions-dir" => {
                let value = it
                    .next()
                    .unwrap_or_else(|| usage_error("--extensions-dir requires a path"));
                if value.trim().is_empty() {
                    usage_error("--extensions-dir must not be empty");
                }
                args.extensions_dirs.push(PathBuf::from(value));
            }
            "--workspace" => {
                let value = it
                    .next()
                    .unwrap_or_else(|| usage_error("--workspace requires a path"));
                if value.trim().is_empty() {
                    usage_error("--workspace must not be empty");
                }
                args.workspace = Some(PathBuf::from(value));
            }
            "--out" => {
                let value = it
                    .next()
                    .unwrap_or_else(|| usage_error("--out requires a path"));
                if value.trim().is_empty() {
                    usage_error("--out must not be empty");
                }
                args.out = PathBuf::from(value);
            }
            "--markdown" | "--md" => {
                let value = it
                    .next()
                    .unwrap_or_else(|| usage_error("--markdown requires a path"));
                if value.trim().is_empty() {
                    usage_error("--markdown must not be empty");
                }
                args.markdown = PathBuf::from(value);
                markdown_explicit = true;
            }
            "--timeout" => {
                let value = it
                    .next()
                    .unwrap_or_else(|| usage_error("--timeout requires seconds"));
                let parsed: u64 = value
                    .parse()
                    .unwrap_or_else(|_| usage_error("--timeout must be a positive integer"));
                if parsed == 0 || parsed > 3600 {
                    usage_error("--timeout must be between 1 and 3600 seconds");
                }
                args.timeout_secs = parsed;
            }
            "--only" => {
                let value = it
                    .next()
                    .unwrap_or_else(|| usage_error("--only requires a substring"));
                if value.trim().is_empty() {
                    usage_error("--only must not be empty");
                }
                args.only.push(value);
            }
            "--list-only" => args.list_only = true,
            "--headless" => args.headless = true,
            "--json" => args.json = true,
            "--keep-temp" => args.keep_temp = true,
            "--verbose" | "-v" => args.verbose = true,
            other => {
                eprintln!("ext-audit: unknown argument: {other}");
                usage_error("invalid argument");
            }
        }
    }

    if args.extensions_dirs.is_empty() {
        args.extensions_dirs = vscode_extensions_dirs();
        if args.extensions_dirs.is_empty() {
            if let Some(home) = std::env::var_os("HOME") {
                args.extensions_dirs
                    .push(PathBuf::from(home).join(".vscode/extensions"));
            }
        }
    }
    if !markdown_explicit {
        args.markdown = if args.out == PathBuf::from(DEFAULT_OUT) {
            PathBuf::from(DEFAULT_MARKDOWN)
        } else if args.out.extension().is_some() {
            args.out.with_extension("md")
        } else {
            PathBuf::from(format!("{}.md", args.out.display()))
        };
    }
    args
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn absolute_lexical(path: &Path) -> PathBuf {
    if path.is_absolute() {
        lexical_normalize(path)
    } else {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        lexical_normalize(&cwd.join(path))
    }
}

fn format_unix_utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rem = seconds % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

struct TempDirGuard {
    path: PathBuf,
    keep: bool,
}

impl TempDirGuard {
    fn new(path: PathBuf, keep: bool) -> Self {
        Self { path, keep }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

// ---------------------------------------------------------------------------
// Version / folder-name handling (mirrors host.js discovery)
// ---------------------------------------------------------------------------

fn parse_extension_folder_name(name: &str) -> Option<(String, Option<String>)> {
    static RE: OnceLock<fancy_regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        fancy_regex::Regex::new(
            r"^(.+)-(\d+\.\d+\.\d+(?:-(?!(?:linux|alpine|darwin|win32|web|freebsd|openbsd|sunos)(?:-[A-Za-z0-9]+)*$)[0-9A-Za-z]+(?:\.[0-9A-Za-z]+)*)?)(?:-((?:linux|alpine|darwin|win32|web|freebsd|openbsd|sunos)(?:-[A-Za-z0-9]+)*))?$",
        )
        .expect("extension folder regex must compile")
    });
    let caps = re.captures(name).ok()??;
    let folder_id = caps.get(1)?.as_str().to_string();
    let version = caps
        .get(2)
        .map(|m| m.as_str().to_string())
        .filter(|value| !value.is_empty());
    Some((folder_id, version))
}

#[derive(Debug)]
struct ParsedVersion {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<Vec<String>>,
}

fn parse_leading_u64(text: &str) -> u64 {
    let mut digits = String::new();
    for ch in text.trim_start().chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else {
            break;
        }
    }
    digits.parse::<u64>().unwrap_or(0)
}

fn parse_version_for_compare(version: Option<&str>) -> ParsedVersion {
    let raw = version.unwrap_or("").trim();
    let mut core = raw;
    if let Some(pos) = core.find('+') {
        core = &core[..pos];
    }
    let mut prerelease = None;
    if let Some(pos) = core.find('-') {
        prerelease = Some(core[pos + 1..].split('.').map(str::to_string).collect());
        core = &core[..pos];
    }
    let mut numbers = core.split('.');
    let major = parse_leading_u64(numbers.next().unwrap_or(""));
    let minor = parse_leading_u64(numbers.next().unwrap_or(""));
    let patch = parse_leading_u64(numbers.next().unwrap_or(""));
    ParsedVersion {
        major,
        minor,
        patch,
        prerelease,
    }
}

fn cmp_versions(a: Option<&str>, b: Option<&str>) -> Ordering {
    let left = parse_version_for_compare(a);
    let right = parse_version_for_compare(b);
    match left.major.cmp(&right.major) {
        Ordering::Equal => {}
        other => return other,
    }
    match left.minor.cmp(&right.minor) {
        Ordering::Equal => {}
        other => return other,
    }
    match left.patch.cmp(&right.patch) {
        Ordering::Equal => {}
        other => return other,
    }
    match (&left.prerelease, &right.prerelease) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(l), Some(r)) => {
            let len = l.len().max(r.len());
            for i in 0..len {
                let Some(ls) = l.get(i) else {
                    return Ordering::Less;
                };
                let Some(rs) = r.get(i) else {
                    return Ordering::Greater;
                };
                if ls == rs {
                    continue;
                }
                let ln = !ls.is_empty() && ls.chars().all(|c| c.is_ascii_digit());
                let rn = !rs.is_empty() && rs.chars().all(|c| c.is_ascii_digit());
                if ln && rn {
                    let lv = ls.parse::<u64>().unwrap_or(0);
                    let rv = rs.parse::<u64>().unwrap_or(0);
                    return lv.cmp(&rv);
                }
                if ln != rn {
                    return if ln {
                        Ordering::Less
                    } else {
                        Ordering::Greater
                    };
                }
                return ls.cmp(rs);
            }
            Ordering::Equal
        }
    }
}

// ---------------------------------------------------------------------------
// Static scan model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum ManifestState {
    Missing,
    ParseError(String),
    Ok(Value),
}

#[derive(Clone, Debug)]
struct ScanRecord {
    entry_name: String,
    extension_dir: PathBuf,
    name: String,
    publisher: String,
    id: String,
    version: String,
    manifest: Value,
    order: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DirectoryRecord {
    dir: String,
    folder_name: String,
    status: String,
    id: Option<String>,
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MissingManifest {
    dir: String,
    folder_name: String,
    reason: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ParseProblem {
    dir: String,
    folder_name: String,
    package_json: String,
    error: String,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanError {
    dir: String,
    error: String,
}

#[derive(Clone, Debug, Default)]
struct ScanResult {
    selected: Vec<ScanRecord>,
    directories: Vec<DirectoryRecord>,
    missing_manifests: Vec<MissingManifest>,
    parse_errors: Vec<ParseProblem>,
    scan_errors: Vec<ScanError>,
}

// ---------------------------------------------------------------------------
// Report model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Issue {
    severity: String,
    code: String,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct EntryCheck {
    requested: String,
    resolved: Option<String>,
    exists: bool,
    resolution: String,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ActivationEvents {
    declared: Vec<String>,
    implicit: Vec<String>,
    effective: Vec<String>,
    unsupported: Vec<String>,
    unsupported_kinds: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CommandDecl {
    command: String,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ViewRef {
    container: String,
    id: String,
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    when: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ContainerRef {
    location: String,
    id: String,
    title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    icon: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AssetRef {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    path: String,
    exists: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CustomEditorRef {
    view_type: String,
    display_name: String,
    selectors: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ContributionCounts {
    commands: usize,
    views: usize,
    view_containers: usize,
    webview_views: usize,
    menus: usize,
    workbench_menus: usize,
    keybindings: usize,
    languages: usize,
    grammars: usize,
    themes: usize,
    icon_themes: usize,
    custom_editors: usize,
    chat_participants: usize,
    views_welcome: usize,
    submenus: usize,
    snippets: usize,
    configuration_properties: usize,
    debuggers: usize,
    task_definitions: usize,
    all: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct UiContributions {
    commands: Vec<CommandDecl>,
    views: Vec<ViewRef>,
    view_containers: Vec<ContainerRef>,
    themes: Vec<AssetRef>,
    icon_themes: Vec<AssetRef>,
    grammars: Vec<AssetRef>,
    languages: Vec<String>,
    custom_editors: Vec<CustomEditorRef>,
    chat_participants: Vec<String>,
    webview_views: Vec<String>,
    menu_locations: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ManifestValidation {
    package_json: String,
    present: bool,
    syntactically_valid: bool,
    valid: bool,
    entry_valid: bool,
    parse_error: Option<String>,
    main: Option<EntryCheck>,
    browser: Option<EntryCheck>,
    issues: Vec<Issue>,
    error_count: usize,
    warning_count: usize,
    unsupported_manifest_fields: Vec<String>,
    unsupported_contributes_fields: Vec<String>,
    unknown_contributes_fields: Vec<String>,
    known_contributes_fields: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HostExtensionInfo {
    path: String,
    enabled: bool,
    failed: bool,
    failed_reason: Option<String>,
    version: String,
    main: String,
    contribution_counts: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NotificationSummary {
    level: String,
    text: String,
    kind: String,
    count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    attributed_extension: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExtensionReport {
    id: String,
    name: String,
    publisher: String,
    display_name: String,
    version: String,
    dir: String,
    folder_name: String,
    kind: String,
    main: Option<String>,
    browser: Option<String>,
    manifest_path: String,
    manifest_validation: ManifestValidation,
    activation_events: ActivationEvents,
    contributes: ContributionCounts,
    ui_contributions: UiContributions,
    commands_contributed: Vec<String>,
    contributed_command_details: Vec<CommandDecl>,
    has_activate_command_contributions: bool,
    listed_in_host: bool,
    host_extension: Option<HostExtensionInfo>,
    activation_status: String,
    activation_evidence: Vec<String>,
    expected_to_activate: bool,
    trigger_reasons: Vec<String>,
    errors: Vec<String>,
    activation_failure_stack: Option<String>,
    notifications: Vec<NotificationSummary>,
    log_excerpts: Vec<String>,
    host_commands: Vec<String>,
    missing_host_commands: Vec<String>,
    extra_host_commands: Vec<String>,
    /// Preferred filename/extension per language declared in manifests.
    /// Used only to make synthetic trigger files realistic (for example a
    /// `.prisma` file for Prisma's schema loader); not serialized.
    #[serde(skip)]
    language_file_hints: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CategorySummary {
    category: String,
    source: String,
    severity: String,
    count: usize,
    extensions: Vec<String>,
    examples: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TopError {
    error: String,
    category: String,
    count: usize,
    extensions: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UiPromptSummary {
    kind: String,
    title: String,
    detail: String,
    count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    attributed_extension: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OutputChannelSummary {
    channel: String,
    events: u64,
    bytes: u64,
    sample: String,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct HostReport {
    spawned: bool,
    started: bool,
    pid: Option<u32>,
    ready: bool,
    ready_ms: Option<u64>,
    observation_ms: u64,
    ready_timed_out: bool,
    activation_timed_out: bool,
    shutdown_timed_out: bool,
    timed_out: bool,
    crashed: bool,
    exited_early: bool,
    exit_observed: bool,
    exit_code: Option<i32>,
    shutdown_exit_code: Option<i32>,
    start_error: Option<String>,
    workbench: bool,
    workspace: String,
    temp_dir: Option<String>,
    listed_extensions: usize,
    ready_commands: usize,
    activated: usize,
    failed: usize,
    inactive: usize,
    pending_timeout: usize,
    not_listed: usize,
    expected_activations: usize,
    event_counts: BTreeMap<String, u64>,
    request_ack_counts: BTreeMap<String, u64>,
    ui_prompt_counts: BTreeMap<String, u64>,
    observed_prompts: Vec<UiPromptSummary>,
    output_channels: Vec<OutputChannelSummary>,
    unattributed_error_logs: Vec<String>,
    logs_dropped: u64,
    notifications_dropped: u64,
    prompts_dropped: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct HostContributionTotals {
    themes: usize,
    icon_themes: usize,
    views: usize,
    view_containers: usize,
    menus: usize,
    keybindings: usize,
    languages: usize,
    grammars: usize,
    chat_participants: usize,
    view_welcomes: usize,
    custom_editors: usize,
    submenus: usize,
    icons: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct SummaryReport {
    extensions_dirs_scanned: usize,
    directories: usize,
    manifests_found: usize,
    manifests_missing: usize,
    parse_errors: usize,
    unique_extensions: usize,
    audited_extensions: usize,
    duplicate_directories: usize,
    with_main: usize,
    with_browser: usize,
    browser_only: usize,
    declarative: usize,
    missing_entry_files: usize,
    manifest_error_extensions: usize,
    manifest_warning_extensions: usize,
    listed_by_host: usize,
    activated: usize,
    failed: usize,
    inactive: usize,
    pending_timeout: usize,
    not_listed: usize,
    host_exited: usize,
    untested: usize,
    commands_contributed: usize,
    commands_advertised: usize,
    command_mismatches: usize,
    notifications_seen: u64,
    messages_seen: u64,
    host_ready: bool,
    host_crashed: bool,
    host_timed_out: bool,
    static_contribution_totals: HostContributionTotals,
    host_contribution_totals: HostContributionTotals,
    failure_categories: Vec<CategorySummary>,
    top_errors: Vec<TopError>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReportMode {
    workbench: bool,
    list_only: bool,
    headless: bool,
    timeout_seconds: u64,
    only: Vec<String>,
    extensions_dirs: Vec<String>,
    workspace: String,
    workspace_is_temporary: bool,
    out_json: String,
    out_markdown: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AuditReport {
    schema_version: u32,
    generated_at: String,
    generated_at_unix: u64,
    tool: String,
    mode: ReportMode,
    summary: SummaryReport,
    host: HostReport,
    extensions: Vec<ExtensionReport>,
    missing_manifests: Vec<MissingManifest>,
    parse_errors: Vec<ParseProblem>,
    scan_errors: Vec<ScanError>,
    directories: Vec<DirectoryRecord>,
    notifications: Vec<NotificationSummary>,
    host_logs: Vec<String>,
    temp_dir_kept: Option<String>,
}

// ---------------------------------------------------------------------------
// Static discovery (mirrors host.js discoverExtensions)
// ---------------------------------------------------------------------------

fn read_manifest_state(extension_dir: &Path) -> ManifestState {
    let package_path = extension_dir.join("package.json");
    let bytes = match fs::read(&package_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return ManifestState::Missing,
        Err(err) => return ManifestState::ParseError(format!("cannot read package.json: {err}")),
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => ManifestState::Ok(Value::Object(map)),
        Ok(_) => ManifestState::ParseError("package.json root is not a JSON object".to_string()),
        Err(err) => ManifestState::ParseError(err.to_string()),
    }
}

fn manifest_identity(manifest: &Value, fallback_name: &str) -> (String, String, String) {
    let name = manifest
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(fallback_name)
        .to_string();
    let publisher = manifest
        .get("publisher")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let id = if publisher.is_empty() {
        name.clone()
    } else {
        format!("{publisher}.{name}")
    };
    (name, publisher, id)
}

fn manifest_version_string(manifest: &Value) -> String {
    manifest
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("0.0.0")
        .to_string()
}

#[derive(Clone, Debug)]
struct StandardCandidate {
    entry_name: String,
    extension_dir: PathBuf,
    version: Option<String>,
    order: usize,
}

#[derive(Clone, Debug)]
struct StandardGroup {
    folder_id: String,
    candidates: Vec<StandardCandidate>,
    winner: usize,
    try_order: Vec<usize>,
}

enum CandidateRef {
    Standard { group: usize, candidate: usize },
    NonStandard(StandardCandidate),
}

struct ResolvedCandidate {
    candidate: StandardCandidate,
    manifest: Value,
    name: String,
    publisher: String,
    id: String,
    version: String,
}

fn resolve_standard_group(
    group: &StandardGroup,
    cache: &HashMap<PathBuf, ManifestState>,
) -> Option<ResolvedCandidate> {
    let mut fallback: Option<ResolvedCandidate> = None;
    for index in &group.try_order {
        let candidate = &group.candidates[*index];
        let Some(ManifestState::Ok(manifest)) = cache.get(&candidate.extension_dir) else {
            continue;
        };
        let (name, publisher, id) = manifest_identity(manifest, &candidate.entry_name);
        let record = ResolvedCandidate {
            candidate: candidate.clone(),
            version: manifest_version_string(manifest),
            manifest: manifest.clone(),
            name,
            publisher,
            id,
        };
        let manifest_version = manifest.get("version").and_then(Value::as_str);
        let id_matches = record.id.to_lowercase() == group.folder_id.to_lowercase();
        let version_matches = manifest_version == candidate.version.as_deref();
        if id_matches && version_matches {
            return Some(record);
        }
        if fallback.is_none() {
            fallback = Some(record);
        }
    }
    fallback
}

fn scan_extensions(extensions_dirs: &[PathBuf]) -> ScanResult {
    let mut result = ScanResult::default();
    let mut seen_dirs: HashSet<String> = HashSet::new();
    let mut cache: HashMap<PathBuf, ManifestState> = HashMap::new();
    let mut order_counter = 0usize;
    let mut selected_by_id: HashMap<String, ScanRecord> = HashMap::new();
    let mut all_dirs: Vec<(PathBuf, String, bool)> = Vec::new(); // dir, folder, standard
    let mut standard_winner_dirs: HashSet<PathBuf> = HashSet::new();

    for raw_dir in extensions_dirs {
        if raw_dir.as_os_str().is_empty() {
            continue;
        }
        let resolved_dir = absolute_lexical(raw_dir);
        let seen_key = resolved_dir.to_string_lossy().into_owned();
        if !seen_dirs.insert(seen_key) {
            continue;
        }
        let read_dir = match fs::read_dir(&resolved_dir) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                result.scan_errors.push(ScanError {
                    dir: resolved_dir.to_string_lossy().into_owned(),
                    error: err.to_string(),
                });
                continue;
            }
        };
        let mut entries: Vec<(String, PathBuf, bool)> = Vec::new();
        for entry in read_dir.flatten() {
            let folder_name = entry.file_name().to_string_lossy().into_owned();
            let path = resolved_dir.join(entry.file_name());
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            let is_dir = if file_type.is_dir() {
                true
            } else if file_type.is_symlink() {
                fs::metadata(&path)
                    .map(|meta| meta.is_dir())
                    .unwrap_or(false)
            } else {
                false
            };
            if is_dir {
                entries.push((folder_name, path, file_type.is_symlink()));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let mut groups: Vec<StandardGroup> = Vec::new();
        let mut group_index: HashMap<String, usize> = HashMap::new();
        let mut candidates: Vec<CandidateRef> = Vec::new();
        for (folder_name, extension_dir, _is_symlink) in &entries {
            let order = order_counter;
            order_counter += 1;
            let parsed = parse_extension_folder_name(folder_name);
            if let Some((folder_id, version)) = parsed {
                let key = folder_id.to_lowercase();
                let group_idx = if let Some(idx) = group_index.get(&key) {
                    *idx
                } else {
                    let idx = groups.len();
                    group_index.insert(key, idx);
                    groups.push(StandardGroup {
                        folder_id: folder_id.clone(),
                        candidates: Vec::new(),
                        winner: 0,
                        try_order: Vec::new(),
                    });
                    idx
                };
                let cand_idx = groups[group_idx].candidates.len();
                groups[group_idx].candidates.push(StandardCandidate {
                    entry_name: folder_name.clone(),
                    extension_dir: extension_dir.clone(),
                    version,
                    order,
                });
                candidates.push(CandidateRef::Standard {
                    group: group_idx,
                    candidate: cand_idx,
                });
                all_dirs.push((extension_dir.clone(), folder_name.clone(), true));
            } else {
                cache
                    .entry(extension_dir.clone())
                    .or_insert_with(|| read_manifest_state(extension_dir));
                candidates.push(CandidateRef::NonStandard(StandardCandidate {
                    entry_name: folder_name.clone(),
                    extension_dir: extension_dir.clone(),
                    version: None,
                    order,
                }));
                all_dirs.push((extension_dir.clone(), folder_name.clone(), false));
            }
        }

        for group in &mut groups {
            if group.candidates.is_empty() {
                continue;
            }
            let mut winner = 0usize;
            for i in 1..group.candidates.len() {
                if cmp_versions(
                    group.candidates[i].version.as_deref(),
                    group.candidates[winner].version.as_deref(),
                ) == Ordering::Greater
                {
                    winner = i;
                }
            }
            let mut rest: Vec<usize> = (0..group.candidates.len())
                .filter(|idx| *idx != winner)
                .collect();
            rest.sort_by(|a, b| {
                let left = &group.candidates[*a];
                let right = &group.candidates[*b];
                cmp_versions(left.version.as_deref(), right.version.as_deref())
                    .reverse()
                    .then(left.order.cmp(&right.order))
            });
            group.winner = winner;
            let mut try_order = vec![winner];
            try_order.extend(rest);
            group.try_order = try_order;
        }

        // Read all manifests for validation and cache them for host-equivalent resolution.
        for (extension_dir, _folder_name, _standard) in &all_dirs {
            cache
                .entry(extension_dir.clone())
                .or_insert_with(|| read_manifest_state(extension_dir));
        }
        for group in &groups {
            standard_winner_dirs.insert(group.candidates[group.winner].extension_dir.clone());
        }

        let mut selected_in_dir: Vec<ScanRecord> = Vec::new();
        for candidate_ref in &candidates {
            let resolved = match candidate_ref {
                CandidateRef::Standard { group, candidate } => {
                    let group = &groups[*group];
                    if *candidate != group.winner {
                        continue;
                    }
                    resolve_standard_group(group, &cache)
                }
                CandidateRef::NonStandard(candidate) => {
                    let Some(ManifestState::Ok(manifest)) = cache.get(&candidate.extension_dir)
                    else {
                        continue;
                    };
                    let (name, publisher, id) = manifest_identity(manifest, &candidate.entry_name);
                    Some(ResolvedCandidate {
                        candidate: candidate.clone(),
                        version: manifest_version_string(manifest),
                        manifest: manifest.clone(),
                        name,
                        publisher,
                        id,
                    })
                }
            };
            let Some(resolved) = resolved else {
                continue;
            };
            let record = ScanRecord {
                entry_name: resolved.candidate.entry_name,
                extension_dir: resolved.candidate.extension_dir,
                name: resolved.name,
                publisher: resolved.publisher,
                id: resolved.id,
                version: resolved.version,
                manifest: resolved.manifest,
                order: resolved.candidate.order,
            };
            let id_key = record.id.trim().to_lowercase();
            let should_replace = match selected_by_id.get(&id_key) {
                None => true,
                Some(existing) => {
                    cmp_versions(Some(&record.version), Some(&existing.version))
                        == Ordering::Greater
                }
            };
            if should_replace {
                selected_by_id.insert(id_key, record);
            } else {
                // Keep for directory classification; selected record stays the winner.
                selected_in_dir.push(record);
            }
        }
        let _ = selected_in_dir;
    }

    // Classify every discovered directory for the report.
    for (extension_dir, folder_name, standard) in &all_dirs {
        let state = cache
            .get(extension_dir)
            .cloned()
            .unwrap_or_else(|| read_manifest_state(extension_dir));
        match &state {
            ManifestState::Missing => {
                let reason = "package.json not found".to_string();
                result.missing_manifests.push(MissingManifest {
                    dir: extension_dir.to_string_lossy().into_owned(),
                    folder_name: folder_name.clone(),
                    reason: reason.clone(),
                });
                result.directories.push(DirectoryRecord {
                    dir: extension_dir.to_string_lossy().into_owned(),
                    folder_name: folder_name.clone(),
                    status: "missing-manifest".to_string(),
                    id: None,
                    version: None,
                    reason: Some(reason),
                });
            }
            ManifestState::ParseError(error) => {
                let package_json = extension_dir
                    .join("package.json")
                    .to_string_lossy()
                    .into_owned();
                result.parse_errors.push(ParseProblem {
                    dir: extension_dir.to_string_lossy().into_owned(),
                    folder_name: folder_name.clone(),
                    package_json,
                    error: error.clone(),
                });
                result.directories.push(DirectoryRecord {
                    dir: extension_dir.to_string_lossy().into_owned(),
                    folder_name: folder_name.clone(),
                    status: "parse-error".to_string(),
                    id: None,
                    version: None,
                    reason: Some(error.clone()),
                });
            }
            ManifestState::Ok(manifest) => {
                let (_, _, id) = manifest_identity(manifest, folder_name);
                let version = manifest_version_string(manifest);
                let id_key = id.trim().to_lowercase();
                let selected_dir = selected_by_id
                    .get(&id_key)
                    .map(|record| record.extension_dir.as_path());
                let status = if selected_dir == Some(extension_dir.as_path()) {
                    "selected".to_string()
                } else if selected_dir.is_some() {
                    "duplicate-shadowed".to_string()
                } else if *standard && !standard_winner_dirs.contains(extension_dir) {
                    "shadowed-standard-version".to_string()
                } else {
                    "unselected".to_string()
                };
                let reason = if status == "duplicate-shadowed" {
                    selected_dir.map(|dir| format!("shadowed by {}", dir.display()))
                } else if status == "shadowed-standard-version" {
                    Some("older or lower-priority version folder".to_string())
                } else {
                    None
                };
                result.directories.push(DirectoryRecord {
                    dir: extension_dir.to_string_lossy().into_owned(),
                    folder_name: folder_name.clone(),
                    status,
                    id: Some(id),
                    version: Some(version),
                    reason,
                });
            }
        }
    }

    let mut selected: Vec<ScanRecord> = selected_by_id.into_values().collect();
    selected.sort_by_key(|record| record.order);
    result.selected = selected;
    result
}

// ---------------------------------------------------------------------------
// Manifest validation and report conversion
// ---------------------------------------------------------------------------

const IMPLEMENTED_CONTRIBUTES: &[&str] = &[
    "commands",
    "configuration",
    "configurationDefaults",
    "menus",
    "views",
    "viewsContainers",
    "viewsWelcome",
    "themes",
    "iconThemes",
    "icons",
    "keybindings",
    "languages",
    "grammars",
    "chatParticipants",
    "customEditors",
    "submenus",
    "problemMatchers",
    "problemPatterns",
    "languageModelTools",
    "languageModelChatProviders",
    "colors",
];

const KNOWN_VSCODE_CONTRIBUTES: &[&str] = &[
    "authentication",
    "breakpoints",
    "chatParticipants",
    "colors",
    "commands",
    "configuration",
    "configurationDefaults",
    "customEditors",
    "debuggers",
    "grammars",
    "icons",
    "iconThemes",
    "jsonValidation",
    "keybindings",
    "languageModelChatProviders",
    "languageModelTools",
    "languages",
    "localizations",
    "markdown.previewScripts",
    "markdown.previewStyles",
    "menus",
    "notebookRenderer",
    "notebooks",
    "problemMatchers",
    "problemPatterns",
    "productIconThemes",
    "resourceLabelFormatters",
    "semanticTokenModifiers",
    "semanticTokenScopes",
    "semanticTokenTypes",
    "snippets",
    "submenus",
    "taskDefinitions",
    "terminal",
    "themes",
    "typescriptServerPlugins",
    "views",
    "viewsContainers",
    "viewsWelcome",
    "walkthroughs",
    "yamlValidation",
];

const UNSUPPORTED_MANIFEST_FIELDS: &[&str] = &[
    "api",
    "browser",
    "capabilities",
    "enabledApiProposals",
    "extensionDependencies",
    "extensionKind",
    "extensionOptionalDependencies",
    "extensionPack",
    "l10n",
    "pricing",
    "workspaceTrust",
];

const WORKBENCH_MENU_LOCATIONS: &[&str] = &[
    "commandPalette",
    "editor/context",
    "editor/title",
    "editor/title/context",
    "explorer/context",
    "view/title",
    "view/item/context",
    "scm/title",
    "scm/resourceState/context",
    "scm/resourceGroup/context",
    "scm/resourceFolder/context",
    "webview/context",
    "statusBar/remoteIndicator",
];

fn supported_activation_event(event: &str) -> bool {
    if matches!(
        event,
        "*" | "onStartupFinished"
            | "onDebug"
            | "onDebugInitialConfigurations"
            | "onDebugDynamicConfigurations"
    ) {
        return true;
    }
    let Some((prefix, rest)) = event.split_once(':') else {
        return false;
    };
    let supported_prefix = matches!(
        prefix,
        "onLanguage"
            | "workspaceContains"
            | "onCommand"
            | "onView"
            | "onCustomEditor"
            | "onChatParticipant"
            | "onTaskType"
            | "onUri"
            | "onWebviewPanel"
            | "onTerminalProfile"
            | "onDebugResolve"
    );
    supported_prefix && !rest.trim().is_empty()
}

fn activation_event_kind(event: &str) -> String {
    if event == "*" {
        return "*".to_string();
    }
    match event.split_once(':') {
        Some((prefix, _)) => prefix.to_string(),
        None => event.to_string(),
    }
}

fn node_entry_candidates(base: &Path, requested: &str) -> Vec<(String, PathBuf)> {
    let raw = if Path::new(requested).is_absolute() {
        lexical_normalize(Path::new(requested))
    } else {
        lexical_normalize(&base.join(requested))
    };
    let mut js = raw.as_os_str().to_os_string();
    js.push(".js");
    let js_path = PathBuf::from(js);
    let index_path = raw.join("index.js");
    vec![
        ("file".to_string(), raw),
        ("file+.js".to_string(), js_path),
        ("dir/index.js".to_string(), index_path),
    ]
}

fn check_entry(base: &Path, _field: &str, requested: &str) -> EntryCheck {
    let candidates = node_entry_candidates(base, requested);
    for (label, path) in &candidates {
        if path.is_file() {
            return EntryCheck {
                requested: requested.to_string(),
                resolved: Some(path.to_string_lossy().into_owned()),
                exists: true,
                resolution: label.clone(),
            };
        }
    }
    let checked = candidates
        .iter()
        .map(|(_, path)| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(", ");
    EntryCheck {
        requested: requested.to_string(),
        resolved: None,
        exists: false,
        resolution: format!("not found; checked {checked}"),
    }
}

fn add_issue(
    issues: &mut Vec<Issue>,
    error_count: &mut usize,
    warning_count: &mut usize,
    severity: &str,
    code: &str,
    message: impl Into<String>,
    path: Option<String>,
) {
    if severity == "error" {
        *error_count += 1;
    } else if severity == "warning" {
        *warning_count += 1;
    }
    issues.push(Issue {
        severity: severity.to_string(),
        code: code.to_string(),
        message: message.into(),
        path,
    });
}

fn resolve_asset_path(base: &Path, raw: &str) -> (String, Option<PathBuf>, bool) {
    let trimmed = raw.trim();
    let joined = if Path::new(trimmed).is_absolute() {
        lexical_normalize(Path::new(trimmed))
    } else {
        lexical_normalize(&base.join(trimmed))
    };
    let base_norm = absolute_lexical(base);
    let inside = joined.starts_with(&base_norm);
    let exists = joined.is_file();
    (
        joined.to_string_lossy().into_owned(),
        inside.then_some(joined),
        exists,
    )
}

fn str_field<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(Value::as_str)
}

fn build_extension_report(record: &ScanRecord, only: &[String]) -> ExtensionReport {
    let manifest = &record.manifest;
    let dir = &record.extension_dir;
    let dir_str = dir.to_string_lossy().into_owned();
    let package_json = dir.join("package.json").to_string_lossy().into_owned();

    let mut issues: Vec<Issue> = Vec::new();
    let mut error_count = 0usize;
    let mut warning_count = 0usize;

    // Main/browser entry validation.
    let main_value = manifest.get("main");
    let main = match main_value {
        None => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                add_issue(
                    &mut issues,
                    &mut error_count,
                    &mut warning_count,
                    "warning",
                    "empty-main",
                    "main is an empty string; treated as no entry point",
                    None,
                );
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(_) => {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "error",
                "invalid-main-field",
                "main must be a non-empty string",
                None,
            );
            None
        }
    };
    let browser_value = manifest.get("browser");
    let browser = match browser_value {
        None => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                add_issue(
                    &mut issues,
                    &mut error_count,
                    &mut warning_count,
                    "warning",
                    "empty-browser",
                    "browser is an empty string; treated as no browser entry point",
                    None,
                );
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(_) => {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "error",
                "invalid-browser-field",
                "browser must be a non-empty string",
                None,
            );
            None
        }
    };

    let main_check = main.as_ref().map(|requested| {
        let check = check_entry(dir, "main", requested);
        if !check.exists {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "error",
                "missing-main-entry",
                format!(
                    "main entry not found (Node resolution file, +.js, dir/index.js): {}",
                    check.resolution
                ),
                Some(format!("main: {requested}")),
            );
        }
        let normalized = node_entry_candidates(dir, requested)
            .first()
            .map(|(_, path)| path.clone());
        if let Some(path) = normalized {
            if !path.starts_with(&absolute_lexical(dir)) {
                add_issue(
                    &mut issues,
                    &mut error_count,
                    &mut warning_count,
                    "warning",
                    "entry-outside-extension",
                    format!(
                        "main resolves outside the extension directory: {}",
                        path.display()
                    ),
                    Some("main".to_string()),
                );
            }
        }
        check
    });
    let browser_check = browser.as_ref().map(|requested| {
        let check = check_entry(dir, "browser", requested);
        if !check.exists {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "error",
                "missing-browser-entry",
                format!(
                    "browser entry not found (Node resolution file, +.js, dir/index.js): {}",
                    check.resolution
                ),
                Some(format!("browser: {requested}")),
            );
        }
        check
    });

    let kind = if main.is_some() {
        "main"
    } else if browser.is_some() {
        "browser-only"
    } else {
        "declarative"
    }
    .to_string();
    if main.is_none() && browser.is_some() {
        add_issue(
            &mut issues,
            &mut error_count,
            &mut warning_count,
            "warning",
            "browser-only-extension",
            "extension has only a browser entry; bucode's Bun host loads main only",
            Some("browser".to_string()),
        );
    }

    // Core manifest fields.
    if manifest
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none()
    {
        add_issue(
            &mut issues,
            &mut error_count,
            &mut warning_count,
            "warning",
            "missing-name",
            "manifest name is missing or empty; folder name is used at discovery",
            None,
        );
    }
    if manifest.get("publisher").and_then(Value::as_str).is_none() {
        add_issue(
            &mut issues,
            &mut error_count,
            &mut warning_count,
            "warning",
            "missing-publisher",
            "manifest publisher is missing; extension id will not be publisher-qualified",
            None,
        );
    }
    if manifest.get("version").and_then(Value::as_str).is_none() {
        add_issue(
            &mut issues,
            &mut error_count,
            &mut warning_count,
            "warning",
            "missing-version",
            "manifest version is missing; host uses 0.0.0",
            None,
        );
    }

    // Activation events (declared + host-generated implicit events).
    let mut activation_events = ActivationEvents::default();
    let mut activation_seen: HashSet<String> = HashSet::new();
    match manifest.get("activationEvents") {
        None => {}
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(event) = item.as_str() {
                    activation_events.declared.push(event.to_string());
                    if activation_seen.insert(event.to_string()) {
                        activation_events.effective.push(event.to_string());
                    }
                } else {
                    add_issue(
                        &mut issues,
                        &mut error_count,
                        &mut warning_count,
                        "warning",
                        "invalid-activation-event",
                        "activationEvents contains a non-string entry",
                        None,
                    );
                }
            }
        }
        Some(_) => {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "error",
                "invalid-activation-events",
                "activationEvents must be an array of strings",
                None,
            );
        }
    }

    let mut language_file_hints: BTreeMap<String, String> = BTreeMap::new();
    let mut contributes = match manifest.get("contributes") {
        None => Value::Object(serde_json::Map::new()),
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(_) => {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "error",
                "invalid-contributes",
                "contributes must be an object",
                None,
            );
            Value::Object(serde_json::Map::new())
        }
    };
    let contributes_obj = contributes.as_object().cloned().unwrap_or_default();

    // Host-equivalent implicit activation events.
    let mut implicit_events: Vec<String> = Vec::new();
    let mut add_implicit = |event: String| {
        if !event.is_empty()
            && activation_seen.insert(event.clone())
            && !activation_events.effective.contains(&event)
        {
            activation_events.effective.push(event.clone());
            implicit_events.push(event);
        }
    };

    // Contributions summary.
    let mut counts = ContributionCounts::default();
    let mut ui = UiContributions::default();
    let mut command_ids: Vec<String> = Vec::new();
    let mut command_id_seen: HashSet<String> = HashSet::new();
    let mut command_details: Vec<CommandDecl> = Vec::new();

    let raw_commands = contributes_obj
        .get("commands")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in &raw_commands {
        let command = str_field(item, "command").unwrap_or("").trim();
        if command.is_empty() {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "warning",
                "invalid-command-contribution",
                "contributes.commands entry is missing a non-empty command id",
                Some("contributes.commands".to_string()),
            );
            continue;
        }
        if command_id_seen.insert(command.to_string()) {
            command_ids.push(command.to_string());
        }
        let title = str_field(item, "title").unwrap_or(command).to_string();
        let category = str_field(item, "category").map(str::to_string);
        command_details.push(CommandDecl {
            command: command.to_string(),
            title,
            category,
        });
        add_implicit(format!("onCommand:{command}"));
    }
    counts.commands = command_details.len();
    ui.commands = command_details.clone();

    let raw_languages = contributes_obj
        .get("languages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in &raw_languages {
        if let Some(id) = str_field(item, "id")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ui.languages.push(id.to_string());
            add_implicit(format!("onLanguage:{id}"));
            let file_hint = item
                .get("extensions")
                .and_then(Value::as_array)
                .and_then(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .find_map(|ext| {
                            if ext.is_empty()
                                || ext.contains(['/', '\\'])
                                || ext == "."
                                || ext == ".."
                            {
                                return None;
                            }
                            Some(if ext.starts_with('.') {
                                ext.to_string()
                            } else {
                                format!(".{ext}")
                            })
                        })
                })
                .or_else(|| {
                    item.get("filenames")
                        .and_then(Value::as_array)
                        .and_then(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(str::trim)
                                .find_map(|name| {
                                    if name.is_empty()
                                        || name.contains(['/', '\\'])
                                        || name == "."
                                        || name == ".."
                                    {
                                        return None;
                                    }
                                    Some(name.to_string())
                                })
                        })
                });
            if let Some(hint) = file_hint {
                language_file_hints.entry(id.to_string()).or_insert(hint);
            }
            if let Some(config) = str_field(item, "configuration").filter(|s| !s.trim().is_empty())
            {
                let (resolved, _inside, exists) = resolve_asset_path(dir, config);
                if !exists {
                    add_issue(
                        &mut issues,
                        &mut error_count,
                        &mut warning_count,
                        "warning",
                        "missing-referenced-file",
                        format!("language '{id}' configuration file not found: {resolved}"),
                        Some("contributes.languages.configuration".to_string()),
                    );
                }
            }
        }
    }
    counts.languages = raw_languages.len();

    // Views containers and views.
    let mut declared_submenu_ids: HashSet<String> = HashSet::new();
    if let Some(raw_submenus) = contributes_obj.get("submenus").and_then(Value::as_array) {
        for item in raw_submenus {
            if let Some(id) = str_field(item, "id")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                declared_submenu_ids.insert(id.to_string());
            }
        }
    }
    if let Some(containers) = contributes_obj.get("viewsContainers") {
        match containers.as_object() {
            Some(by_location) => {
                for location in ["activitybar", "panel", "secondarySidebar"] {
                    if let Some(items) = by_location.get(location).and_then(Value::as_array) {
                        for item in items {
                            let id = str_field(item, "id").unwrap_or("").trim();
                            if id.is_empty() {
                                continue;
                            }
                            let title = str_field(item, "title")
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or(id);
                            ui.view_containers.push(ContainerRef {
                                location: location.to_string(),
                                id: id.to_string(),
                                title: title.to_string(),
                                icon: str_field(item, "icon").map(str::to_string),
                            });
                        }
                    }
                }
            }
            None => {
                add_issue(
                    &mut issues,
                    &mut error_count,
                    &mut warning_count,
                    "warning",
                    "invalid-views-containers",
                    "contributes.viewsContainers must be an object keyed by container location",
                    Some("contributes.viewsContainers".to_string()),
                );
            }
        }
    }
    counts.view_containers = ui.view_containers.len();

    if let Some(views) = contributes_obj.get("views") {
        match views.as_object() {
            Some(by_container) => {
                for (container, list) in by_container {
                    let Some(items) = list.as_array() else {
                        continue;
                    };
                    for item in items {
                        let id = str_field(item, "id").unwrap_or("").trim();
                        if id.is_empty() {
                            continue;
                        }
                        let name = str_field(item, "name")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(id);
                        let view_type = str_field(item, "type").unwrap_or("tree");
                        let view = ViewRef {
                            container: container.clone(),
                            id: id.to_string(),
                            name: name.to_string(),
                            kind: view_type.to_string(),
                            when: str_field(item, "when").map(str::to_string),
                        };
                        if view_type == "webview" {
                            ui.webview_views.push(format!("{container}/{id}"));
                            counts.webview_views += 1;
                        }
                        ui.views.push(view);
                        add_implicit(format!("onView:{id}"));
                    }
                }
            }
            None => {
                add_issue(
                    &mut issues,
                    &mut error_count,
                    &mut warning_count,
                    "warning",
                    "invalid-views",
                    "contributes.views must be an object keyed by container id",
                    Some("contributes.views".to_string()),
                );
            }
        }
    }
    counts.views = ui.views.len();

    // Menus (host filters non-workbench locations when workbench=true).
    if let Some(raw_menus) = contributes_obj.get("menus").and_then(Value::as_object) {
        for (location, list) in raw_menus {
            let Some(items) = list.as_array() else {
                continue;
            };
            let mut location_count = 0usize;
            for item in items {
                let has_command = str_field(item, "command")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some();
                let has_submenu = str_field(item, "submenu")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some();
                if !has_command && !has_submenu {
                    continue;
                }
                location_count += 1;
                counts.menus += 1;
                let workbench_location = WORKBENCH_MENU_LOCATIONS.contains(&location.as_str())
                    || declared_submenu_ids.contains(location.as_str());
                if workbench_location {
                    counts.workbench_menus += 1;
                }
            }
            if location_count > 0 {
                ui.menu_locations.insert(location.clone(), location_count);
            }
        }
    } else if contributes_obj.get("menus").is_some() {
        add_issue(
            &mut issues,
            &mut error_count,
            &mut warning_count,
            "warning",
            "invalid-menus",
            "contributes.menus must be an object keyed by menu location",
            Some("contributes.menus".to_string()),
        );
    }

    // Keybindings.
    counts.keybindings = contributes_obj
        .get("keybindings")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);

    // Languages, grammars, themes, icon themes.
    let raw_grammars = contributes_obj
        .get("grammars")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in &raw_grammars {
        let path = str_field(item, "path").unwrap_or("").trim();
        let scope = str_field(item, "scopeName").unwrap_or("").trim();
        if path.is_empty() || scope.is_empty() {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "warning",
                "invalid-grammar-contribution",
                "grammar entry requires non-empty scopeName and path",
                Some("contributes.grammars".to_string()),
            );
            continue;
        }
        let (resolved, inside, exists) = resolve_asset_path(dir, path);
        if !exists {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "warning",
                "missing-referenced-file",
                format!("grammar file not found: {resolved}"),
                Some("contributes.grammars".to_string()),
            );
        } else if inside.is_none() {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "warning",
                "asset-outside-extension",
                format!("grammar path escapes extension directory: {resolved}"),
                Some("contributes.grammars".to_string()),
            );
        }
        ui.grammars.push(AssetRef {
            id: None,
            label: str_field(item, "language").map(str::to_string),
            scope: Some(scope.to_string()),
            path: path.to_string(),
            exists,
        });
    }
    counts.grammars = raw_grammars.len();

    let raw_themes = contributes_obj
        .get("themes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in &raw_themes {
        let path = str_field(item, "path").unwrap_or("").trim();
        let label = str_field(item, "label").unwrap_or("").trim();
        if path.is_empty() || label.is_empty() {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "warning",
                "invalid-theme-contribution",
                "theme entry requires non-empty label and path",
                Some("contributes.themes".to_string()),
            );
            continue;
        }
        let (resolved, inside, exists) = resolve_asset_path(dir, path);
        if !exists {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "warning",
                "missing-referenced-file",
                format!("theme file not found: {resolved}"),
                Some("contributes.themes".to_string()),
            );
        } else if inside.is_none() {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "warning",
                "asset-outside-extension",
                format!("theme path escapes extension directory: {resolved}"),
                Some("contributes.themes".to_string()),
            );
        }
        ui.themes.push(AssetRef {
            id: str_field(item, "id").map(str::to_string),
            label: Some(label.to_string()),
            scope: str_field(item, "uiTheme").map(str::to_string),
            path: path.to_string(),
            exists,
        });
    }
    counts.themes = raw_themes.len();

    let raw_icon_themes = contributes_obj
        .get("iconThemes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in &raw_icon_themes {
        let path = str_field(item, "path").unwrap_or("").trim();
        if path.is_empty() {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "warning",
                "invalid-icon-theme-contribution",
                "iconTheme entry requires a non-empty path",
                Some("contributes.iconThemes".to_string()),
            );
            continue;
        }
        let (resolved, inside, exists) = resolve_asset_path(dir, path);
        if !exists {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "warning",
                "missing-referenced-file",
                format!("icon theme file not found: {resolved}"),
                Some("contributes.iconThemes".to_string()),
            );
        } else if inside.is_none() {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "warning",
                "asset-outside-extension",
                format!("icon theme path escapes extension directory: {resolved}"),
                Some("contributes.iconThemes".to_string()),
            );
        }
        ui.icon_themes.push(AssetRef {
            id: str_field(item, "id").map(str::to_string),
            label: str_field(item, "label").map(str::to_string),
            scope: None,
            path: path.to_string(),
            exists,
        });
    }
    counts.icon_themes = raw_icon_themes.len();

    // Custom editors and webviews.
    let raw_custom_editors = contributes_obj
        .get("customEditors")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in &raw_custom_editors {
        let view_type = str_field(item, "viewType").unwrap_or("").trim();
        if view_type.is_empty() {
            add_issue(
                &mut issues,
                &mut error_count,
                &mut warning_count,
                "warning",
                "invalid-custom-editor",
                "customEditors entry is missing viewType",
                Some("contributes.customEditors".to_string()),
            );
            continue;
        }
        let display_name = str_field(item, "displayName")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(view_type);
        let selectors = item
            .get("selector")
            .and_then(|value| {
                if value.is_array() {
                    Some(value.as_array().map(Vec::len).unwrap_or(0))
                } else if value.is_object() {
                    Some(1)
                } else {
                    None
                }
            })
            .or_else(|| {
                item.get("selectors").and_then(|value| {
                    if value.is_array() {
                        Some(value.as_array().map(Vec::len).unwrap_or(0))
                    } else if value.is_object() {
                        Some(1)
                    } else {
                        None
                    }
                })
            })
            .unwrap_or(0);
        ui.custom_editors.push(CustomEditorRef {
            view_type: view_type.to_string(),
            display_name: display_name.to_string(),
            selectors,
            priority: str_field(item, "priority").map(str::to_string),
        });
        counts.custom_editors += 1;
        add_implicit(format!("onCustomEditor:{view_type}"));
    }
    counts.custom_editors = raw_custom_editors.len();

    // Chat participants.
    let raw_chat = contributes_obj
        .get("chatParticipants")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for item in &raw_chat {
        let id = str_field(item, "id").unwrap_or("").trim();
        if id.is_empty() {
            continue;
        }
        ui.chat_participants.push(id.to_string());
        add_implicit(format!("onChatParticipant:{id}"));
    }
    counts.chat_participants = raw_chat.len();

    counts.views_welcome = contributes_obj
        .get("viewsWelcome")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    counts.submenus = contributes_obj
        .get("submenus")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    counts.snippets = contributes_obj
        .get("snippets")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    counts.debuggers = contributes_obj
        .get("debuggers")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    counts.task_definitions = contributes_obj
        .get("taskDefinitions")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    counts.configuration_properties = {
        let raw_config = contributes_obj.get("configuration");
        let mut total = 0usize;
        match raw_config {
            Some(Value::Array(parts)) => {
                for part in parts {
                    if let Some(props) = part.get("properties").and_then(Value::as_object) {
                        total += props.len();
                    }
                }
            }
            Some(Value::Object(_)) => {
                if let Some(props) = raw_config
                    .and_then(|value| value.get("properties"))
                    .and_then(Value::as_object)
                {
                    total += props.len();
                }
            }
            _ => {}
        }
        total
    };

    // Snippets paths validation.
    if let Some(raw_snippets) = contributes_obj.get("snippets").and_then(Value::as_array) {
        for item in raw_snippets {
            if let Some(path) = str_field(item, "path").filter(|s| !s.trim().is_empty()) {
                let (resolved, _inside, exists) = resolve_asset_path(dir, path);
                if !exists {
                    add_issue(
                        &mut issues,
                        &mut error_count,
                        &mut warning_count,
                        "warning",
                        "missing-referenced-file",
                        format!("snippet file not found: {resolved}"),
                        Some("contributes.snippets".to_string()),
                    );
                }
            }
        }
    }

    // Generic per-key counts (raw array length or object entry count).
    let mut all_counts: BTreeMap<String, usize> = BTreeMap::new();
    for (key, value) in &contributes_obj {
        let count = if let Some(array) = value.as_array() {
            array.len()
        } else if let Some(object) = value.as_object() {
            object.len()
        } else {
            1
        };
        all_counts.insert(key.clone(), count);
    }
    counts.all = all_counts;

    // Unsupported / unknown manifest and contributes fields.
    let mut unsupported_manifest_fields: Vec<String> = manifest
        .as_object()
        .map(|object| {
            object
                .keys()
                .filter(|key| UNSUPPORTED_MANIFEST_FIELDS.contains(&key.as_str()))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    unsupported_manifest_fields.sort();
    if !unsupported_manifest_fields.is_empty() {
        add_issue(
            &mut issues,
            &mut error_count,
            &mut warning_count,
            "warning",
            "unsupported-manifest-fields",
            format!(
                "manifest uses field(s) not implemented by bucode: {}",
                unsupported_manifest_fields.join(", ")
            ),
            None,
        );
    }

    let mut unsupported_contributes: Vec<String> = contributes_obj
        .keys()
        .filter(|key| !IMPLEMENTED_CONTRIBUTES.contains(&key.as_str()))
        .cloned()
        .collect();
    unsupported_contributes.sort();
    if !unsupported_contributes.is_empty() {
        add_issue(
            &mut issues,
            &mut error_count,
            &mut warning_count,
            "warning",
            "unsupported-contributes-fields",
            format!(
                "contributes uses field(s) not implemented by bucode host/workbench: {}",
                unsupported_contributes.join(", ")
            ),
            None,
        );
    }
    let mut unknown_contributes: Vec<String> = contributes_obj
        .keys()
        .filter(|key| !KNOWN_VSCODE_CONTRIBUTES.contains(&key.as_str()))
        .cloned()
        .collect();
    unknown_contributes.sort();
    let mut known_contributes: Vec<String> = contributes_obj.keys().cloned().collect();
    known_contributes.sort();

    // Unsupported activation events.
    let mut unsupported_events: Vec<String> = Vec::new();
    let mut unsupported_kinds: BTreeSet<String> = BTreeSet::new();
    for event in &activation_events.declared {
        if !supported_activation_event(event) {
            unsupported_events.push(event.clone());
            unsupported_kinds.insert(activation_event_kind(event));
        }
    }
    activation_events.unsupported = unsupported_events;
    activation_events.unsupported_kinds = unsupported_kinds.iter().cloned().collect();
    activation_events.implicit = implicit_events;
    if !activation_events.unsupported.is_empty() {
        let counts_by_kind = activation_events.unsupported.iter().fold(
            BTreeMap::<String, usize>::new(),
            |mut map, event| {
                *map.entry(activation_event_kind(event)).or_insert(0) += 1;
                map
            },
        );
        let summary = counts_by_kind
            .iter()
            .map(|(kind, count)| format!("{kind} ({count})"))
            .collect::<Vec<_>>()
            .join(", ");
        add_issue(
            &mut issues,
            &mut error_count,
            &mut warning_count,
            "warning",
            "unsupported-activation-events",
            format!(
                "{} activation event(s) use types not handled by host: {summary}",
                activation_events.unsupported.len()
            ),
            None,
        );
    }

    let entry_valid = !issues.iter().any(|issue| {
        issue.severity == "error"
            && matches!(
                issue.code.as_str(),
                "invalid-main-field" | "invalid-browser-field"
            )
    }) && main_check.as_ref().map(|c| c.exists).unwrap_or(true)
        && browser_check.as_ref().map(|c| c.exists).unwrap_or(true);

    let valid = error_count == 0;
    let validation = ManifestValidation {
        package_json,
        present: true,
        syntactically_valid: true,
        valid,
        entry_valid,
        parse_error: None,
        main: main_check,
        browser: browser_check,
        issues,
        error_count,
        warning_count,
        unsupported_manifest_fields,
        unsupported_contributes_fields: unsupported_contributes,
        unknown_contributes_fields: unknown_contributes,
        known_contributes_fields: known_contributes,
    };

    let display_name = str_field(manifest, "displayName")
        .filter(|s| !s.is_empty())
        .unwrap_or(&record.name)
        .to_string();
    let has_activate_command_contributions = !command_ids.is_empty();
    let _ = &mut contributes;
    let _ = only;

    ExtensionReport {
        id: record.id.clone(),
        name: record.name.clone(),
        publisher: record.publisher.clone(),
        display_name,
        version: record.version.clone(),
        dir: dir_str.clone(),
        folder_name: record.entry_name.clone(),
        kind,
        main,
        browser,
        manifest_path: validation.package_json.clone(),
        manifest_validation: validation,
        activation_events,
        contributes: counts,
        ui_contributions: ui,
        commands_contributed: command_ids,
        contributed_command_details: command_details,
        has_activate_command_contributions,
        listed_in_host: false,
        host_extension: None,
        activation_status: "untested".to_string(),
        activation_evidence: Vec::new(),
        expected_to_activate: false,
        trigger_reasons: Vec::new(),
        errors: Vec::new(),
        activation_failure_stack: None,
        notifications: Vec::new(),
        log_excerpts: Vec::new(),
        host_commands: Vec::new(),
        missing_host_commands: Vec::new(),
        extra_host_commands: Vec::new(),
        language_file_hints,
    }
}

fn matches_only(record: &ScanRecord, needles: &[String]) -> bool {
    if needles.is_empty() {
        return true;
    }
    let haystacks = [
        record.id.to_lowercase(),
        record.name.to_lowercase(),
        record.publisher.to_lowercase(),
        record.entry_name.to_lowercase(),
        record.extension_dir.to_string_lossy().to_lowercase(),
    ];
    needles.iter().any(|needle| {
        let needle = needle.to_lowercase();
        haystacks.iter().any(|haystack| haystack.contains(&needle))
    })
}

// ---------------------------------------------------------------------------
// Workspace fixtures, language triggers, host-equivalent glob matching
// ---------------------------------------------------------------------------

const BASE_FIXTURES: &[(&str, &str, &str)] = &[
    (
        "app.ts",
        "typescript",
        "export const greeting: string = \"hello\";\n",
    ),
    (
        "app.tsx",
        "typescriptreact",
        "export const App = () => <div>hello</div>;\n",
    ),
    (
        "index.js",
        "javascript",
        "const greeting = \"hello\";\nconsole.log(greeting);\n",
    ),
    (
        "index.jsx",
        "javascriptreact",
        "export const App = () => <div>hello</div>;\n",
    ),
    (
        "main.rs",
        "rust",
        "fn main() {\n    println!(\"hello\");\n}\n",
    ),
    (
        "Cargo.toml",
        "toml",
        "[package]\nname = \"audit-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    ),
    (
        "package.json",
        "json",
        "{\n  \"name\": \"audit-fixture\",\n  \"version\": \"0.1.0\",\n  \"private\": true\n}\n",
    ),
    (
        "tsconfig.json",
        "json",
        "{\n  \"compilerOptions\": { \"strict\": true },\n  \"include\": [\"*.ts\", \"*.tsx\"]\n}\n",
    ),
    ("data.json", "json", "{\"audit\": true, \"count\": 3}\n"),
    (
        "README.md",
        "markdown",
        "# Audit Fixture\n\nPolyglot workspace used by ext-audit.\n",
    ),
    (
        "styles.css",
        "css",
        "body {\n  color: #222;\n  background: #fff;\n}\n",
    ),
    (
        "index.html",
        "html",
        "<!doctype html>\n<html><body><h1>Audit fixture</h1></body></html>\n",
    ),
    (
        "config.yaml",
        "yaml",
        "name: audit-fixture\nenabled: true\n",
    ),
    (
        "main.go",
        "go",
        "package main\n\nfunc main() { println(\"hello\") }\n",
    ),
    (
        "main.java",
        "java",
        "public class Main {\n  public static void main(String[] args) { System.out.println(\"hello\"); }\n}\n",
    ),
    (
        "main.c",
        "c",
        "#include <stdio.h>\nint main(void) { puts(\"hello\"); return 0; }\n",
    ),
    (
        "main.cpp",
        "cpp",
        "#include <iostream>\nint main() { std::cout << \"hello\\n\"; return 0; }\n",
    ),
    (
        "main.cs",
        "csharp",
        "using System;\nclass Program { static void Main() { Console.WriteLine(\"hello\"); } }\n",
    ),
    ("main.rb", "ruby", "puts 'hello'\n"),
    (
        "main.php",
        "php",
        "<?php\nfunction greet() { return 'hello'; }\n",
    ),
    ("main.sh", "shellscript", "#!/bin/sh\necho hello\n"),
    ("main.sql", "sql", "SELECT 1 AS audit_fixture;\n"),
    (
        "main.xml",
        "xml",
        "<?xml version=\"1.0\"?>\n<audit><item id=\"1\">hello</item></audit>\n",
    ),
    ("main.swift", "swift", "print(\"hello\")\n"),
    ("main.kt", "kotlin", "fun main() { println(\"hello\") }\n"),
    ("main.lua", "lua", "print(\"hello\")\n"),
    ("main.dart", "dart", "void main() { print('hello'); }\n"),
    (
        "main.vue",
        "vue",
        "<template><div>hello</div></template>\n<script setup lang=\"ts\"></script>\n",
    ),
    (
        "main.svelte",
        "svelte",
        "<script>let name = 'hello';</script>\n<h1>{name}</h1>\n",
    ),
    ("Dockerfile", "dockerfile", "FROM scratch\n"),
    ("Makefile", "makefile", "all:\n\t@echo hello\n"),
    (
        "schema.graphql",
        "graphql",
        "type Query { hello: String }\n",
    ),
    (
        "main.proto",
        "proto",
        "syntax = \"proto3\";\nmessage Audit { string name = 1; }\n",
    ),
    (
        "main.tf",
        "hcl",
        "variable \"audit\" { default = \"fixture\" }\n",
    ),
    ("main.r", "r", "print('hello')\n"),
    ("main.pl", "perl", "print \"hello\\n\";\n"),
    (
        "main.ex",
        "elixir",
        "defmodule Audit do\n  def hello, do: :world\nend\n",
    ),
    ("main.fs", "fsharp", "printfn \"hello\"\n"),
    ("main.hs", "haskell", "main = putStrLn \"hello\"\n"),
    ("main.clj", "clojure", "(println \"hello\")\n"),
    ("main.jl", "julia", "println(\"hello\")\n"),
    (
        "main.tex",
        "latex",
        "\\documentclass{article}\n\\begin{document}\nHello\n\\end{document}\n",
    ),
    (
        "pyrightconfig.json",
        "json",
        "{\n  \"include\": [\".\"],\n  \"typeCheckingMode\": \"basic\"\n}\n",
    ),
    (
        "pyproject.toml",
        "toml",
        "[project]\nname = \"audit-fixture\"\nversion = \"0.1.0\"\nrequires-python = \">=3.9\"\n",
    ),
    (
        "main.py",
        "python",
        "def greet(name: str) -> str:\n    return f\"hello {name}\"\n\nprint(greet(\"audit\"))\n",
    ),
];

#[derive(Clone, Debug)]
struct FixtureDoc {
    path: PathBuf,
    rel_path: String,
    language_id: String,
    text: String,
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut count = 0usize;
    for (idx, _) in text.char_indices() {
        if count == max_chars {
            let mut out = String::with_capacity(idx + 3);
            out.push_str(&text[..idx]);
            out.push('…');
            return out;
        }
        count += 1;
    }
    text.to_string()
}

fn truncate_bytes_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn strip_ansi_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

fn one_line(text: &str) -> String {
    strip_ansi_escapes(text)
        .replace('\r', " ")
        .replace('\n', " ")
        .trim()
        .to_string()
}

/// Minimal syntax-valid content for trigger files whose filename implies a
/// structured format. Generic triggers are plain text so lightweight language
/// servers can safely open them without starting a toolchain-specific parse.
fn trigger_fixture_text(file_name: &str, lang: &str) -> String {
    match file_name {
        "go.mod" => "module example.com/ext-audit\n\ngo 1.22\n".to_string(),
        "go.work" => "go 1.22\n".to_string(),
        "go.sum" => String::new(),
        "go.vet" => "{}\n".to_string(),
        _ if file_name.ends_with(".ipynb") => {
            "{\"cells\":[],\"metadata\":{},\"nbformat\":4,\"nbformat_minor\":5}\n".to_string()
        }
        _ if file_name.ends_with(".json") => "{}\n".to_string(),
        _ => format!("ext-audit language trigger for {lang}\n"),
    }
}

fn prepare_docs(docs_root: &Path, reports: &[ExtensionReport]) -> Result<Vec<FixtureDoc>, String> {
    fs::create_dir_all(docs_root).map_err(|err| {
        format!(
            "failed to create fixture directory {}: {err}",
            docs_root.display()
        )
    })?;
    let mut docs: Vec<FixtureDoc> = Vec::new();
    let mut covered_languages: HashSet<String> = HashSet::new();
    for (rel, lang, text) in BASE_FIXTURES {
        let path = docs_root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create fixture directory {}: {err}",
                    parent.display()
                )
            })?;
        }
        fs::write(&path, text)
            .map_err(|err| format!("failed to write fixture {}: {err}", path.display()))?;
        covered_languages.insert((*lang).to_string());
        docs.push(FixtureDoc {
            path,
            rel_path: (*rel).to_string(),
            language_id: (*lang).to_string(),
            text: (*text).to_string(),
        });
    }

    let mut trigger_langs: BTreeSet<String> = BTreeSet::new();
    for report in reports {
        for event in &report.activation_events.effective {
            if let Some(lang) = event.strip_prefix("onLanguage:") {
                let lang = lang.trim();
                if !lang.is_empty() && !covered_languages.contains(lang) {
                    trigger_langs.insert(lang.to_string());
                }
            }
        }
    }

    let trigger_dir = docs_root.join(".audit-triggers");
    let mut triggers: Vec<FixtureDoc> = Vec::new();
    for (index, lang) in trigger_langs.into_iter().enumerate() {
        let safe: String = lang
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.') {
                    ch
                } else {
                    '_'
                }
            })
            .take(40)
            .collect();
        let safe = if safe.is_empty() {
            "language".to_string()
        } else {
            safe
        };
        let language_dir = trigger_dir.join(format!("trigger-{index:03}-{safe}"));
        fs::create_dir_all(&language_dir).map_err(|err| {
            format!(
                "failed to create trigger directory {}: {err}",
                language_dir.display()
            )
        })?;
        // Give trigger documents a realistic filename from the language's
        // manifest contribution. Some servers (Prisma's schema loader, for
        // example) scan sibling files by extension and misbehave on a bare
        // `.txt` document even though the language id is correct.
        let hint = reports
            .iter()
            .find_map(|report| report.language_file_hints.get(&lang))
            .map(|hint| {
                if hint.starts_with('.') {
                    format!("trigger-{index:03}{hint}")
                } else {
                    hint.clone()
                }
            })
            .unwrap_or_else(|| format!("trigger-{index:03}-{safe}.txt"));
        let rel = format!(".audit-triggers/trigger-{index:03}-{safe}/{hint}");
        let path = docs_root.join(&rel);
        let text = trigger_fixture_text(&hint, &lang);
        fs::write(&path, &text)
            .map_err(|err| format!("failed to write trigger {}: {err}", path.display()))?;
        triggers.push(FixtureDoc {
            path,
            rel_path: rel,
            language_id: lang,
            text,
        });
    }

    // Open Python last: Pylance and the Python extension are the heaviest
    // startup path, and host document dispatch is serialized behind language
    // activation barriers. Startup/workspaceContains triggers run independently.
    let mut ordered: Vec<FixtureDoc> = Vec::new();
    let mut python_docs: Vec<FixtureDoc> = Vec::new();
    for doc in docs.into_iter().chain(triggers.into_iter()) {
        if doc.language_id == "python" {
            python_docs.push(doc);
        } else {
            ordered.push(doc);
        }
    }
    ordered.extend(python_docs);
    Ok(ordered)
}

fn collect_workspace_entries(root: &Path) -> Vec<String> {
    const LIMIT: usize = 20_000;
    let mut entries = Vec::new();
    let mut count = 0usize;
    fn walk(dir: &Path, rel_base: &str, entries: &mut Vec<String>, count: &mut usize) {
        if *count >= LIMIT {
            return;
        }
        let read_dir = match fs::read_dir(dir) {
            Ok(read_dir) => read_dir,
            Err(_) => return,
        };
        for entry in read_dir.flatten() {
            if *count >= LIMIT {
                return;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" || name == "node_modules" {
                continue;
            }
            let rel = if rel_base.is_empty() {
                name.clone()
            } else {
                format!("{rel_base}/{name}")
            };
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            let mut is_dir = file_type.is_dir();
            let mut is_file = file_type.is_file();
            if file_type.is_symlink() {
                // Mirror host.js: file symlinks are followed, directory
                // symlinks are not recursed.
                if let Ok(meta) = fs::metadata(entry.path()) {
                    if meta.is_file() {
                        is_file = true;
                    }
                }
                is_dir = false;
            }
            if !is_dir && !is_file {
                continue;
            }
            *count += 1;
            entries.push(rel.clone());
            if is_dir {
                *count += 1;
                entries.push(format!("{rel}/"));
                if *count < LIMIT {
                    walk(&entry.path(), &rel, entries, count);
                }
            }
        }
    }
    walk(root, "", &mut entries, &mut count);
    entries
}

fn regex_escape_literal(part: &str) -> String {
    let mut out = String::with_capacity(part.len() + 4);
    for ch in part.chars() {
        if ".*+?^${}()|[]\\".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Mirrors host.js `globToRegExp` used by workspaceContains activation.
fn host_glob_regex_source(pattern: &str) -> String {
    let replaced = pattern.replace('\\', "/");
    let text = if let Some(rest) = replaced.strip_prefix("./") {
        rest
    } else if let Some(rest) = replaced.strip_prefix('/') {
        rest
    } else {
        &replaced
    };
    if text.is_empty() {
        return "^$".to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::from("^");
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '*' {
            if i + 1 < chars.len() && chars[i + 1] == '*' {
                i += 1;
                if i + 1 < chars.len() && chars[i + 1] == '/' {
                    i += 1;
                    out.push_str("(?:.*/)?");
                } else {
                    out.push_str(".*");
                }
            } else {
                out.push_str("[^/]*");
            }
        } else if ch == '?' {
            out.push_str("[^/]");
        } else if ch == '{' {
            if let Some(offset) = chars[i + 1..].iter().position(|&c| c == '}') {
                let close = i + 1 + offset;
                let inner: String = chars[i + 1..close].iter().collect();
                let options: Vec<String> = inner.split(',').map(regex_escape_literal).collect();
                out.push_str("(?:");
                out.push_str(&options.join("|"));
                out.push(')');
                i = close;
            } else {
                out.push_str("\\{");
            }
        } else if "+.^$()|[]".contains(ch) {
            out.push('\\');
            out.push(ch);
        } else {
            out.push(ch);
        }
        i += 1;
    }
    out.push('$');
    out
}

fn workspace_pattern_match(
    pattern: &str,
    entries: &[String],
    cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    if let Some(cached) = cache.get(pattern) {
        return cached.clone();
    }
    let source = host_glob_regex_source(pattern);
    let full = format!("(?i){source}");
    let matched = match regex::Regex::new(&full) {
        Ok(re) => entries.iter().find(|entry| re.is_match(entry)).cloned(),
        Err(_) => entries.first().cloned(),
    };
    cache.insert(pattern.to_string(), matched.clone());
    matched
}

fn compute_expected_triggers(
    reports: &mut [ExtensionReport],
    docs: &[FixtureDoc],
    workspace_entries: &[String],
) {
    let mut language_docs: HashMap<String, String> = HashMap::new();
    for doc in docs {
        language_docs
            .entry(doc.language_id.clone())
            .or_insert_with(|| doc.rel_path.clone());
    }
    let mut pattern_cache: HashMap<String, Option<String>> = HashMap::new();
    for report in reports.iter_mut() {
        let mut reasons: Vec<String> = Vec::new();
        for event in &report.activation_events.effective {
            if event == "*" {
                reasons.push("startup:*".to_string());
            } else if event == "onStartupFinished" {
                reasons.push("startup:onStartupFinished".to_string());
            } else if let Some(lang) = event.strip_prefix("onLanguage:") {
                let lang = lang.trim();
                if let Some(rel) = language_docs.get(lang) {
                    reasons.push(format!("onLanguage:{lang} -> didOpen({rel})"));
                }
            } else if let Some(raw_pattern) = event.strip_prefix("workspaceContains:") {
                let pattern = raw_pattern.trim();
                if pattern.is_empty() {
                    continue;
                }
                if let Some(hit) =
                    workspace_pattern_match(pattern, workspace_entries, &mut pattern_cache)
                {
                    reasons.push(format!("workspaceContains:{pattern} -> matched {hit}"));
                }
            }
        }
        let total = reasons.len();
        if total > 16 {
            reasons.truncate(16);
            reasons.push(format!("… {} more matching triggers", total - 16));
        }
        report.trigger_reasons = reasons;
        report.expected_to_activate = !report.trigger_reasons.is_empty();
    }
}

// ---------------------------------------------------------------------------
// Host runtime and event attribution
// ---------------------------------------------------------------------------

fn contains_bounded_word(haystack: &str, needle: &str) -> bool {
    let mut offset = 0usize;
    while let Some(found) = haystack[offset..].find(needle) {
        let start = offset + found;
        let end = start + needle.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .map(|c| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(true);
        let after_ok = haystack[end..]
            .chars()
            .next()
            .map(|c| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(true);
        if before_ok && after_ok {
            return true;
        }
        let step = haystack[start..]
            .chars()
            .next()
            .map(char::len_utf8)
            .unwrap_or(1);
        offset = start + step;
        if offset >= haystack.len() {
            break;
        }
    }
    false
}

fn error_like(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    // Node/Bun deprecation notices are warnings, not extension failures; they
    // still stay in the raw host log for diagnostics.
    if lower.contains("deprecationwarning:") || lower.contains("experimentalwarning:") {
        return false;
    }
    if [
        "error",
        "errors",
        "exception",
        "failed",
        "failure",
        "fatal",
        "unhandled",
        "typeerror",
        "referenceerror",
        "syntaxerror",
        "rangeerror",
    ]
    .iter()
    .any(|needle| contains_bounded_word(&lower, needle))
    {
        return true;
    }
    [
        "cannot find",
        "can't find",
        "enoent",
        "eacces",
        "is not a function",
        "is not a constructor",
        "cannot read propert",
        "undefined is not",
        "has not been registered",
        "not supported",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn classify_activation_failure(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    if lower.contains("getdiagnostics")
        || lower.contains("is not a function")
        || lower.contains("is not a constructor")
        || lower.contains("cannot read propert")
        || lower.contains("cannot read properties")
        || lower.contains("undefined is not")
        || lower.contains("reading '")
        || lower.contains("not implemented")
        || lower.contains("is not defined")
    {
        "activation:missing-or-broken-api"
    } else if lower.contains("cannot find module")
        || lower.contains("module not found")
        || lower.contains("main file not found")
        || lower.contains("err_module_not_found")
        || lower.contains("failed to resolve import")
    {
        "activation:module-not-found"
    } else if lower.contains("err_require_esm")
        || lower.contains("cannot use import statement")
        || lower.contains("unexpected token")
        || lower.contains("top-level await")
        || lower.contains("exports is not defined")
    {
        "activation:module-format-or-syntax"
    } else if lower.contains("enoent") || lower.contains("no such file") {
        "activation:missing-file"
    } else if lower.contains("eacces") || lower.contains("permission denied") {
        "activation:permission"
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "activation:timeout"
    } else {
        "activation:runtime-error"
    }
}

fn event_type_name(event: &ExtHostEvent) -> &'static str {
    match event {
        ExtHostEvent::Ready { .. } => "ready",
        ExtHostEvent::ExtensionFailed { .. } => "extensionFailed",
        ExtHostEvent::Log { .. } => "log",
        ExtHostEvent::Message { .. } => "message",
        ExtHostEvent::UiRequest { .. } => "uiRequest",
        ExtHostEvent::ProgressStart { .. } => "progressStart",
        ExtHostEvent::ProgressUpdate { .. } => "progressUpdate",
        ExtHostEvent::ProgressEnd { .. } => "progressEnd",
        ExtHostEvent::StatusBar { .. } => "statusBar",
        ExtHostEvent::ApplyEdits { .. } => "applyEdits",
        ExtHostEvent::CommandResult { .. } => "commandResult",
        ExtHostEvent::Output { .. } => "output",
        ExtHostEvent::Diagnostics { .. } => "diagnostics",
        ExtHostEvent::SettingUpdate { .. } => "settingUpdate",
        ExtHostEvent::ContextKey { .. } => "contextKey",
        ExtHostEvent::OpenDocument { .. } => "openDocument",
        ExtHostEvent::ShowDocument { .. } => "showDocument",
        ExtHostEvent::SaveDocument { .. } => "saveDocument",
        ExtHostEvent::SaveAll { .. } => "saveAll",
        ExtHostEvent::ApplyWorkspaceEdit { .. } => "applyWorkspaceEdit",
        ExtHostEvent::ClipboardRead { .. } => "clipboardRead",
        ExtHostEvent::ClipboardWrite { .. } => "clipboardWrite",
        ExtHostEvent::OpenExternal { .. } => "openExternal",
        ExtHostEvent::OutputShow { .. } => "outputShow",
        ExtHostEvent::TerminalCreate { .. } => "terminalCreate",
        ExtHostEvent::TerminalSendText { .. } => "terminalSendText",
        ExtHostEvent::TerminalShow { .. } => "terminalShow",
        ExtHostEvent::TerminalHide { .. } => "terminalHide",
        ExtHostEvent::TerminalDispose { .. } => "terminalDispose",
        ExtHostEvent::TerminalPtyWrite { .. } => "terminalPtyWrite",
        ExtHostEvent::TerminalPtyExit { .. } => "terminalPtyExit",
        ExtHostEvent::DebugStart { .. } => "debugStart",
        ExtHostEvent::DebugStop { .. } => "debugStop",
        ExtHostEvent::DebugAddBreakpoints { .. } => "debugAddBreakpoints",
        ExtHostEvent::DebugRemoveBreakpoints { .. } => "debugRemoveBreakpoints",
        ExtHostEvent::TreeProvider { .. } => "treeProvider",
        ExtHostEvent::TreeRefresh { .. } => "treeRefresh",
        ExtHostEvent::TreeChildren { .. } => "treeChildren",
        ExtHostEvent::WebviewCreated { .. } => "webviewCreated",
        ExtHostEvent::WebviewUpdate { .. } => "webviewUpdate",
        ExtHostEvent::WebviewPostMessage { .. } => "webviewPostMessage",
        ExtHostEvent::WebviewReveal { .. } => "webviewReveal",
        ExtHostEvent::WebviewDispose { .. } => "webviewDispose",
        ExtHostEvent::WebviewViewUpdate { .. } => "webviewViewUpdate",
        ExtHostEvent::WebviewViewPostMessage { .. } => "webviewViewPostMessage",
        ExtHostEvent::WebviewViewShow { .. } => "webviewViewShow",
        ExtHostEvent::FocusView { .. } => "focusView",
        ExtHostEvent::FocusViewContainer { .. } => "focusViewContainer",
        ExtHostEvent::LanguageConfiguration { .. } => "languageConfiguration",
        ExtHostEvent::LanguageResponse { .. } => "languageResponse",
        ExtHostEvent::ChatOpen { .. } => "chatOpen",
        ExtHostEvent::InlineChatStart { .. } => "inlineChatStart",
        ExtHostEvent::ChatPart { .. } => "chatPart",
        ExtHostEvent::ChatFollowups { .. } => "chatFollowups",
        ExtHostEvent::ChatDone { .. } => "chatDone",
        ExtHostEvent::Notification { .. } => "notification",
        ExtHostEvent::ShowQuickPick { .. } => "showQuickPick",
        ExtHostEvent::ShowInputBox { .. } => "showInputBox",
        ExtHostEvent::CreateTerminal { .. } => "createTerminal",
        ExtHostEvent::InsertSnippet { .. } => "applySnippet",
        ExtHostEvent::ExecuteTask { .. } => "executeTask",
        ExtHostEvent::TaskOutput { .. } => "taskOutput",
        ExtHostEvent::TaskClose { .. } => "taskClose",
        ExtHostEvent::TaskTerminate { .. } => "taskTerminate",
        ExtHostEvent::TaskByNameResult { .. } => "taskByNameResult",
        ExtHostEvent::DebugConsoleAppend { .. } => "debugConsoleAppend",
        ExtHostEvent::DebugProvideConfigurationsResult { .. } => "debugProvideConfigurationsResult",
        ExtHostEvent::DebugResolveConfigurationResult { .. } => "debugResolveConfigurationResult",
        ExtHostEvent::DebugAdapterDescriptorResult { .. } => "debugAdapterDescriptorResult",
        ExtHostEvent::Exited { .. } => "exited",
    }
}

fn push_excerpt(report: &mut ExtensionReport, text: &str) {
    if report.log_excerpts.len() >= MAX_EXCERPT_LINES_PER_EXT {
        return;
    }
    let sanitized = strip_ansi_escapes(text.trim());
    let clean = truncate_chars(sanitized.trim(), 1200);
    if clean.is_empty() || report.log_excerpts.iter().any(|line| line == &clean) {
        return;
    }
    report.log_excerpts.push(clean);
}

fn add_error(report: &mut ExtensionReport, error: &str, front: bool) {
    let clean = truncate_chars(&one_line(error), 600);
    if clean.is_empty() || report.errors.iter().any(|existing| existing == &clean) {
        return;
    }
    if front {
        report.errors.insert(0, clean);
        if report.errors.len() > 48 {
            report.errors.truncate(48);
        }
    } else if report.errors.len() < 48 {
        report.errors.push(clean);
    }
}

fn record_ext_notification(report: &mut ExtensionReport, level: &str, text: &str, kind: &str) {
    let clean = truncate_chars(&one_line(text), 500);
    if let Some(existing) = report
        .notifications
        .iter_mut()
        .find(|item| item.level == level && item.text == clean && item.kind == kind)
    {
        existing.count += 1;
        return;
    }
    if report.notifications.len() < 64 {
        report.notifications.push(NotificationSummary {
            level: level.to_string(),
            text: clean,
            kind: kind.to_string(),
            count: 1,
            attributed_extension: Some(report.id.clone()),
        });
    }
}

fn extension_info_counts(info: &ExtensionInfo) -> BTreeMap<String, usize> {
    let mut map = BTreeMap::new();
    let entries = [
        ("themes", info.themes.len()),
        ("iconThemes", info.icon_themes.len()),
        ("viewContainers", info.view_containers.len()),
        ("views", info.views.len()),
        ("icons", info.icons.len()),
        ("keybindings", info.keybindings.len()),
        ("menus", info.menus.len()),
        ("languages", info.languages.len()),
        ("grammars", info.grammars.len()),
        ("chatParticipants", info.chat_participants.len()),
        ("viewsWelcome", info.view_welcomes.len()),
        ("customEditors", info.custom_editors.len()),
        ("submenus", info.submenus.len()),
    ];
    for (name, count) in entries {
        if count > 0 {
            map.insert(name.to_string(), count);
        }
    }
    map
}

fn attribution_tokens(reports: &[ExtensionReport], host_dirs: &[PathBuf]) -> Vec<(String, usize)> {
    let identities: Vec<String> = reports
        .iter()
        .map(|report| {
            format!(
                "{} {} {} {}",
                report.id, report.name, report.display_name, report.folder_name
            )
            .to_ascii_lowercase()
        })
        .collect();
    let mut tokens: Vec<(String, usize)> = Vec::new();
    let mut add = |token: String, idx: usize| {
        let normalized = token.trim().trim_end_matches('/').to_ascii_lowercase();
        if normalized.len() >= 4 {
            tokens.push((normalized, idx));
        }
    };
    for (idx, report) in reports.iter().enumerate() {
        add(report.id.clone(), idx);
        add(report.dir.clone(), idx);
        if let Some(host_dir) = host_dirs.get(idx) {
            add(host_dir.to_string_lossy().into_owned(), idx);
        }
        let folder = report.folder_name.to_ascii_lowercase();
        if folder.len() >= 8
            && (folder.contains('.') || folder.contains('-') || folder.contains('_'))
        {
            add(folder, idx);
        }
        // Short names/display names attribute output-channel lines such as
        // "rust-analyzer Language Server" or "GitLens" that do not include
        // the full publisher.extension id or install path. Only use labels
        // unique to one extension so generic words like "React" or "Python"
        // do not misattribute logs and prompts.
        for label in [&report.name, &report.display_name] {
            let label = label.trim();
            if label.len() < 4 || label.contains('%') || label.starts_with('[') {
                continue;
            }
            let normalized = label.to_ascii_lowercase();
            let other_match = identities
                .iter()
                .enumerate()
                .any(|(other_idx, identity)| other_idx != idx && identity.contains(&normalized));
            if !other_match {
                add(label.to_string(), idx);
            }
        }
    }
    tokens.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then(a.1.cmp(&b.1)));
    tokens.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);
    tokens
}

enum ProcessEffect {
    None,
    Exited,
}

struct RuntimeState<'a> {
    reports: &'a mut Vec<ExtensionReport>,
    index_by_id: HashMap<String, usize>,
    attr_tokens: Vec<(String, usize)>,
    host_report: HostReport,
    notifications_map: BTreeMap<(String, String, String, Option<String>), u64>,
    prompts_map: BTreeMap<(String, String, String, Option<String>), u64>,
    output_channels: BTreeMap<String, (u64, u64, String)>,
    terminal: HashSet<usize>,
    ready_commands: Vec<CommandContribution>,
    ready_extensions: Vec<ExtensionInfo>,
    host_logs: Vec<String>,
    docs_sent: bool,
    user_settings: serde_json::Map<String, Value>,
    workspace_settings: serde_json::Map<String, Value>,
}

struct HostRunOutput {
    host_report: HostReport,
    ready_commands: Vec<CommandContribution>,
    ready_extensions: Vec<ExtensionInfo>,
    notifications: Vec<NotificationSummary>,
    host_logs: Vec<String>,
}

impl<'a> RuntimeState<'a> {
    fn new(reports: &'a mut Vec<ExtensionReport>, host_dirs: &[PathBuf]) -> Self {
        let mut index_by_id = HashMap::new();
        for (idx, report) in reports.iter().enumerate() {
            index_by_id.insert(report.id.trim().to_ascii_lowercase(), idx);
        }
        let attr_tokens = attribution_tokens(reports, host_dirs);
        Self {
            reports,
            index_by_id,
            attr_tokens,
            host_report: HostReport::default(),
            notifications_map: BTreeMap::new(),
            prompts_map: BTreeMap::new(),
            output_channels: BTreeMap::new(),
            terminal: HashSet::new(),
            ready_commands: Vec::new(),
            ready_extensions: Vec::new(),
            host_logs: Vec::new(),
            docs_sent: false,
            user_settings: serde_json::Map::new(),
            workspace_settings: serde_json::Map::new(),
        }
    }

    fn merged_settings(&self) -> Value {
        let mut merged = self.user_settings.clone();
        for (key, value) in &self.workspace_settings {
            merged.insert(key.clone(), value.clone());
        }
        Value::Object(merged)
    }

    fn attribute(&self, text: &str) -> Option<usize> {
        let lower = text.to_ascii_lowercase();
        for (token, idx) in &self.attr_tokens {
            if lower.contains(token) {
                return Some(*idx);
            }
        }
        None
    }

    fn attribute_channel(&self, channel: &str) -> Option<usize> {
        let lower = channel.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        let mut exact: BTreeSet<usize> = BTreeSet::new();
        let mut prefix: Vec<(usize, usize)> = Vec::new();
        for (idx, report) in self.reports.iter().enumerate() {
            for raw in [&report.name, &report.display_name, &report.id] {
                let label = raw.trim().to_ascii_lowercase();
                if label.is_empty() || label.contains('%') {
                    continue;
                }
                if lower == label {
                    exact.insert(idx);
                } else if label.len() >= 4
                    && (lower.starts_with(&format!("{label} "))
                        || lower.starts_with(&format!("{label}("))
                        || lower.starts_with(&format!("{label} -")))
                {
                    prefix.push((label.len(), idx));
                }
            }
        }
        if exact.len() == 1 {
            return exact.into_iter().next();
        }
        if let Some((best_len, _)) = prefix.iter().copied().max_by_key(|(len, _)| *len) {
            let best: BTreeSet<usize> = prefix
                .into_iter()
                .filter(|(len, _)| *len == best_len)
                .map(|(_, idx)| idx)
                .collect();
            if best.len() == 1 {
                return best.into_iter().next();
            }
        }
        None
    }

    fn bump_ack(&mut self, kind: &str) {
        *self
            .host_report
            .request_ack_counts
            .entry(kind.to_string())
            .or_insert(0) += 1;
    }

    fn push_unattributed_error(&mut self, text: &str) {
        let clean = truncate_chars(&one_line(text), 800);
        if clean.is_empty()
            || self
                .host_report
                .unattributed_error_logs
                .iter()
                .any(|existing| existing == &clean)
        {
            return;
        }
        if self.host_report.unattributed_error_logs.len() < 200 {
            self.host_report.unattributed_error_logs.push(clean);
        }
    }

    fn add_notification(&mut self, level: &str, text: &str, kind: &str, attr: Option<usize>) {
        let clean = truncate_chars(&one_line(text), 500);
        let attr_id = attr.map(|idx| self.reports[idx].id.clone());
        let key = (level.to_string(), clean.clone(), kind.to_string(), attr_id);
        if let Some(count) = self.notifications_map.get_mut(&key) {
            *count += 1;
        } else if self.notifications_map.len() < MAX_GLOBAL_NOTIFICATIONS {
            self.notifications_map.insert(key, 1);
        } else {
            self.host_report.notifications_dropped += 1;
        }
        if let Some(idx) = attr {
            record_ext_notification(&mut self.reports[idx], level, &clean, kind);
        }
    }

    fn add_prompt(&mut self, kind: &str, title: &str, detail: &str, attr: Option<usize>) {
        *self
            .host_report
            .ui_prompt_counts
            .entry(kind.to_string())
            .or_insert(0) += 1;
        let title_clean = truncate_chars(&one_line(title), 200);
        let detail_clean = truncate_chars(&one_line(detail), 320);
        let attr_id = attr.map(|idx| self.reports[idx].id.clone());
        let key = (kind.to_string(), title_clean, detail_clean, attr_id);
        if let Some(count) = self.prompts_map.get_mut(&key) {
            *count += 1;
        } else if self.prompts_map.len() < MAX_GLOBAL_PROMPTS {
            self.prompts_map.insert(key, 1);
        } else {
            self.host_report.prompts_dropped += 1;
        }
    }

    fn record_log(&mut self, message: &str) {
        let bounded = truncate_chars(message, MAX_LOG_LINE);
        if self.host_logs.len() < MAX_GLOBAL_LOG_LINES {
            self.host_logs.push(bounded.clone());
        } else {
            self.host_report.logs_dropped += 1;
        }

        let trimmed = message.trim();
        let mut attributed: Option<usize> = None;
        let mut explicit_status = false;
        let mut handled_error = false;

        if let Some(after_open) = trimmed.strip_prefix('[') {
            if let Some(close) = after_open.find(']') {
                let id_text = &after_open[..close];
                if let Some(&idx) = self.index_by_id.get(&id_text.trim().to_ascii_lowercase()) {
                    attributed = Some(idx);
                    let rest = after_open[close + 1..].trim();
                    if rest == "activated" {
                        explicit_status = true;
                        let report = &mut self.reports[idx];
                        if report.activation_status != "failed" {
                            report.activation_status = "activated".to_string();
                        }
                        if !report
                            .activation_evidence
                            .iter()
                            .any(|line| line == "host logged: activated")
                        {
                            report
                                .activation_evidence
                                .push("host logged: activated".to_string());
                        }
                        if let Some(info) = report.host_extension.as_mut() {
                            info.failed = false;
                            info.failed_reason = None;
                        }
                        self.terminal.insert(idx);
                    } else if let Some(stack_text) = rest.strip_prefix("activation failed:") {
                        explicit_status = true;
                        let stack = stack_text.trim();
                        let first_line = stack.lines().next().unwrap_or("activation failed").trim();
                        let report = &mut self.reports[idx];
                        report.activation_status = "failed".to_string();
                        report.activation_failure_stack = Some(truncate_chars(stack, 8000));
                        if !report
                            .activation_evidence
                            .iter()
                            .any(|line| line == "host logged: activation failed")
                        {
                            report
                                .activation_evidence
                                .push("host logged: activation failed".to_string());
                        }
                        if let Some(info) = report.host_extension.as_mut() {
                            info.failed = true;
                            info.failed_reason = Some(truncate_chars(first_line, 400));
                        }
                        self.terminal.insert(idx);
                    } else if let Some(err_text) = rest.strip_prefix("deactivate failed:") {
                        handled_error = true;
                        add_error(&mut self.reports[idx], err_text.trim(), true);
                    }
                }
            }
        }

        if attributed.is_none() {
            attributed = self.attribute(message);
        }

        if let Some(idx) = attributed {
            push_excerpt(&mut self.reports[idx], &bounded);
            if !explicit_status && !handled_error && error_like(message) {
                add_error(&mut self.reports[idx], message, false);
            }
        } else if error_like(message) {
            self.push_unattributed_error(message);
        }
    }

    fn record_output(&mut self, channel: &str, text: &str) {
        let clean_text = strip_ansi_escapes(text);
        {
            let entry =
                self.output_channels
                    .entry(channel.to_string())
                    .or_insert((0, 0, String::new()));
            entry.0 += 1;
            entry.1 += text.len() as u64;
            if entry.2.len() < MAX_OUTPUT_SAMPLE {
                let remaining = MAX_OUTPUT_SAMPLE - entry.2.len();
                let piece = truncate_bytes_boundary(&clean_text, remaining);
                entry.2.push_str(piece);
            }
        }
        let channel_attr = self
            .attribute(channel)
            .or_else(|| self.attribute_channel(channel));
        for line in clean_text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let attr = self.attribute(line).or(channel_attr);
            if let Some(idx) = attr {
                push_excerpt(
                    &mut self.reports[idx],
                    &format!("[output:{channel}] {line}"),
                );
                if error_like(line) {
                    add_error(&mut self.reports[idx], line, false);
                }
            } else if error_like(line) {
                self.push_unattributed_error(line);
            }
        }
    }

    fn process_event(
        &mut self,
        host: &ExtensionHost,
        event: ExtHostEvent,
        docs: &[FixtureDoc],
        started: Instant,
        shutdown_requested: bool,
    ) -> ProcessEffect {
        let event_name = event_type_name(&event);
        *self
            .host_report
            .event_counts
            .entry(event_name.to_string())
            .or_insert(0) += 1;

        match event {
            ExtHostEvent::Ready {
                extensions,
                commands,
            } => {
                self.host_report.ready = true;
                self.host_report.ready_ms = Some(started.elapsed().as_millis() as u64);
                self.host_report.listed_extensions = extensions.len();
                self.host_report.ready_commands = commands.len();
                self.ready_commands = commands;
                self.ready_extensions = extensions.clone();
                for info in &extensions {
                    if let Some(&idx) = self.index_by_id.get(&info.id.trim().to_ascii_lowercase()) {
                        let report = &mut self.reports[idx];
                        report.listed_in_host = true;
                        report.host_extension = Some(HostExtensionInfo {
                            path: info.path.to_string_lossy().into_owned(),
                            enabled: info.enabled,
                            failed: info.failed,
                            failed_reason: info.failed_reason.clone(),
                            version: info.version.clone(),
                            main: info.main.clone(),
                            contribution_counts: extension_info_counts(info),
                        });
                    }
                }
                if !self.docs_sent {
                    self.docs_sent = true;
                    let active_doc = docs
                        .iter()
                        .find(|doc| doc.rel_path == "app.ts")
                        .or_else(|| docs.iter().find(|doc| doc.language_id != "python"))
                        .or_else(|| docs.first());
                    if let Some(doc) = active_doc {
                        host.set_active_editor(Some(
                            ActiveEditorSnapshot::new(
                                doc.path.clone(),
                                doc.language_id.clone(),
                                doc.text.clone(),
                            )
                            .with_version(1),
                        ));
                    }
                    for doc in docs {
                        host.did_open(
                            doc.path.clone(),
                            doc.language_id.clone(),
                            doc.text.clone(),
                            1,
                        );
                    }
                }
            }
            ExtHostEvent::ExtensionFailed { id, error } => {
                if let Some(&idx) = self.index_by_id.get(&id.trim().to_ascii_lowercase()) {
                    let report = &mut self.reports[idx];
                    report.activation_status = "failed".to_string();
                    add_error(report, &error, true);
                    report
                        .activation_failure_stack
                        .get_or_insert_with(|| truncate_chars(&error, 8000));
                    if !report
                        .activation_evidence
                        .iter()
                        .any(|line| line == "host reported extensionFailed")
                    {
                        report
                            .activation_evidence
                            .push("host reported extensionFailed".to_string());
                    }
                    if let Some(info) = report.host_extension.as_mut() {
                        info.failed = true;
                        info.failed_reason = Some(truncate_chars(&error, 400));
                    }
                    self.terminal.insert(idx);
                } else {
                    self.push_unattributed_error(&format!(
                        "extensionFailed for unknown extension {id}: {error}"
                    ));
                }
            }
            ExtHostEvent::Log { message } => self.record_log(&message),
            ExtHostEvent::Message { level, text } => {
                let attr = self.attribute(&text);
                self.add_notification(&level, &text, "message", attr);
                if level == "error" {
                    if let Some(idx) = attr {
                        add_error(&mut self.reports[idx], &text, false);
                    }
                }
            }
            ExtHostEvent::Notification {
                request_id,
                level,
                text,
                items,
            } => {
                let _ = host.send_ui_response(request_id, Value::Null);
                self.bump_ack("notification");
                let attr = self.attribute(&text);
                self.add_notification(&level, &text, "notification", attr);
                let items_text = items.join(" | ");
                let detail = if items_text.is_empty() {
                    text.clone()
                } else {
                    format!("{text} [{items_text}]")
                };
                self.add_prompt("notification", &level, &detail, attr);
            }
            ExtHostEvent::UiRequest {
                request_id,
                kind,
                title,
                message,
                prompt,
                placeholder,
                items,
                ..
            } => {
                let _ = host.send_ui_response(request_id, Value::Null);
                self.bump_ack("uiRequest");
                let item_labels = items
                    .iter()
                    .take(5)
                    .map(|item| item.label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut detail_parts: Vec<String> = Vec::new();
                if !message.trim().is_empty() {
                    detail_parts.push(message.trim().to_string());
                }
                if !prompt.trim().is_empty() {
                    detail_parts.push(prompt.trim().to_string());
                }
                if !placeholder.trim().is_empty() {
                    detail_parts.push(format!("placeholder: {}", placeholder.trim()));
                }
                if !item_labels.is_empty() {
                    detail_parts.push(format!("items: {item_labels}"));
                }
                let detail = detail_parts.join(" | ");
                let combined = format!("{title} {message} {prompt} {placeholder} {item_labels}");
                let attr = self.attribute(&combined);
                self.add_prompt(&kind, &title, &detail, attr);
            }
            ExtHostEvent::ShowQuickPick {
                request_id,
                items,
                title,
                place_holder,
                can_pick_many,
            } => {
                let _ = host.send_ui_response(request_id, Value::Null);
                self.bump_ack("showQuickPick");
                let item_labels = items
                    .iter()
                    .take(5)
                    .map(|item| item.label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                let detail = format!(
                    "{}{}{} ({} items{})",
                    place_holder.trim(),
                    if place_holder.trim().is_empty() {
                        ""
                    } else {
                        " | "
                    },
                    item_labels,
                    items.len(),
                    if can_pick_many { ", multi" } else { "" }
                );
                let combined = format!("{title} {place_holder} {item_labels}");
                let attr = self.attribute(&combined);
                self.add_prompt("quickPick", &title, &detail, attr);
            }
            ExtHostEvent::ShowInputBox {
                request_id,
                title,
                prompt,
                place_holder,
                value,
                password,
            } => {
                let _ = host.send_ui_response(request_id, Value::Null);
                self.bump_ack("showInputBox");
                let detail = format!(
                    "{}{}{}{}",
                    prompt.trim(),
                    if prompt.trim().is_empty() { "" } else { " | " },
                    place_holder.trim(),
                    if password {
                        " | password"
                    } else if value.is_empty() {
                        ""
                    } else {
                        " | prefilled"
                    }
                );
                let combined = format!("{title} {prompt} {place_holder}");
                let attr = self.attribute(&combined);
                self.add_prompt("inputBox", &title, &detail, attr);
            }
            ExtHostEvent::SettingUpdate {
                request_id,
                key,
                value,
                target,
            } => {
                // Keep configuration updates in the audit's ephemeral
                // in-memory snapshot (never user config files) and acknowledge
                // success just like the workbench does, so extensions that
                // await/fire-and-forget update() behave normally.
                if !key.is_empty() {
                    let layer = if matches!(target, Some(2) | Some(3)) {
                        &mut self.workspace_settings
                    } else {
                        &mut self.user_settings
                    };
                    if value.is_null() {
                        layer.remove(&key);
                    } else {
                        layer.insert(key, value);
                    }
                    host.update_settings(self.merged_settings());
                }
                host.ack_setting_update(request_id, true, None);
                self.bump_ack("settingUpdate");
            }
            ExtHostEvent::ApplyEdits { request_id, .. } => {
                host.ack_edit(request_id, false);
                self.bump_ack("applyEdits");
            }
            ExtHostEvent::InsertSnippet { request_id, .. } => {
                host.ack_edit(request_id, false);
                self.bump_ack("applySnippet");
            }
            ExtHostEvent::ShowDocument { request_id, .. } => {
                host.ack_request(
                    request_id,
                    false,
                    Some("ext-audit: showing documents disabled".to_string()),
                );
                self.bump_ack("showDocument");
            }
            ExtHostEvent::SaveDocument { request_id, .. } => {
                host.ack_request(
                    request_id,
                    false,
                    Some("ext-audit: saving documents disabled".to_string()),
                );
                self.bump_ack("saveDocument");
            }
            ExtHostEvent::SaveAll { request_id, .. } => {
                host.ack_request(
                    request_id,
                    false,
                    Some("ext-audit: saving disabled".to_string()),
                );
                self.bump_ack("saveAll");
            }
            ExtHostEvent::ApplyWorkspaceEdit { request_id, .. } => {
                host.ack_request(
                    request_id,
                    false,
                    Some("ext-audit: workspace edits disabled".to_string()),
                );
                self.bump_ack("applyWorkspaceEdit");
            }
            ExtHostEvent::ClipboardRead { request_id } => {
                host.ack_request_value(request_id, true, None, json!(""));
                self.bump_ack("clipboardRead");
            }
            ExtHostEvent::ClipboardWrite { request_id, .. } => {
                host.ack_request(
                    request_id,
                    false,
                    Some("ext-audit: clipboard writes disabled".to_string()),
                );
                self.bump_ack("clipboardWrite");
            }
            ExtHostEvent::OpenExternal { request_id, .. } => {
                host.ack_request(
                    request_id,
                    false,
                    Some("ext-audit: opening external URIs disabled".to_string()),
                );
                self.bump_ack("openExternal");
            }
            ExtHostEvent::ExecuteTask { request_id, .. } => {
                host.ack_task(
                    request_id,
                    false,
                    Some("ext-audit: task execution disabled".to_string()),
                );
                self.bump_ack("executeTask");
            }
            ExtHostEvent::DebugStart { request_id, .. } => {
                let _ = host.send(ExtHostMessage::AckDebug {
                    id: request_id,
                    ok: false,
                    error: Some("ext-audit: debug launches disabled".to_string()),
                    breakpoints: None,
                });
                self.bump_ack("debugStart");
            }
            ExtHostEvent::DebugStop { request_id, .. } => {
                let _ = host.send(ExtHostMessage::AckDebug {
                    id: request_id,
                    ok: false,
                    error: Some("ext-audit: debug control disabled".to_string()),
                    breakpoints: None,
                });
                self.bump_ack("debugStop");
            }
            ExtHostEvent::DebugAddBreakpoints { request_id, .. } => {
                let _ = host.send(ExtHostMessage::AckDebug {
                    id: request_id,
                    ok: false,
                    error: Some("ext-audit: breakpoint mutation disabled".to_string()),
                    breakpoints: None,
                });
                self.bump_ack("debugAddBreakpoints");
            }
            ExtHostEvent::DebugRemoveBreakpoints { request_id, .. } => {
                let _ = host.send(ExtHostMessage::AckDebug {
                    id: request_id,
                    ok: false,
                    error: Some("ext-audit: breakpoint mutation disabled".to_string()),
                    breakpoints: None,
                });
                self.bump_ack("debugRemoveBreakpoints");
            }
            ExtHostEvent::Output { channel, text } => self.record_output(&channel, &text),
            ExtHostEvent::Exited { code } => {
                self.host_report.exit_observed = true;
                self.host_report.exit_code = code;
                if !shutdown_requested {
                    self.host_report.exited_early = true;
                    self.host_report.crashed = true;
                } else {
                    self.host_report.shutdown_exit_code = code;
                }
                return ProcessEffect::Exited;
            }
            _ => {}
        }
        ProcessEffect::None
    }
}

fn finish_runtime(state: RuntimeState<'_>) -> HostRunOutput {
    let RuntimeState {
        host_report,
        notifications_map,
        prompts_map,
        output_channels,
        ready_commands,
        ready_extensions,
        host_logs,
        ..
    } = state;
    let mut host_report = host_report;
    let mut prompts: Vec<UiPromptSummary> = prompts_map
        .into_iter()
        .map(|((kind, title, detail, attr), count)| UiPromptSummary {
            kind,
            title,
            detail,
            count,
            attributed_extension: attr,
        })
        .collect();
    prompts.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then(a.kind.cmp(&b.kind))
            .then(a.detail.cmp(&b.detail))
    });
    host_report.observed_prompts = prompts;

    let mut channels: Vec<OutputChannelSummary> = output_channels
        .into_iter()
        .map(|(channel, (events, bytes, sample))| OutputChannelSummary {
            channel,
            events,
            bytes,
            sample,
        })
        .collect();
    channels.sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.channel.cmp(&b.channel)));
    host_report.output_channels = channels;

    let mut notifications: Vec<NotificationSummary> = notifications_map
        .into_iter()
        .map(|((level, text, kind, attr), count)| NotificationSummary {
            level,
            text,
            kind,
            count,
            attributed_extension: attr,
        })
        .collect();
    notifications.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then(a.kind.cmp(&b.kind))
            .then(a.text.cmp(&b.text))
    });

    HostRunOutput {
        host_report,
        ready_commands,
        ready_extensions,
        notifications,
        host_logs,
    }
}

fn expected_pending(
    reports: &[ExtensionReport],
    expected: &HashSet<usize>,
    terminal: &HashSet<usize>,
) -> bool {
    expected.iter().any(|idx| {
        let report = &reports[*idx];
        if !report.expected_to_activate || !report.listed_in_host {
            return false;
        }
        !terminal.contains(idx)
            && report.activation_status != "activated"
            && report.activation_status != "failed"
    })
}

fn run_host(
    args: &Args,
    workspace_root: &Path,
    temp_root: &Path,
    docs: &[FixtureDoc],
    reports: &mut Vec<ExtensionReport>,
    host_ext_dirs: Vec<PathBuf>,
    host_dirs: Vec<PathBuf>,
    expected: &HashSet<usize>,
) -> HostRunOutput {
    let mut state = RuntimeState::new(reports, &host_dirs);
    state.host_report.workbench = !args.headless;
    state.host_report.workspace = workspace_root.to_string_lossy().into_owned();
    state.host_report.temp_dir = Some(temp_root.to_string_lossy().into_owned());
    state.host_report.expected_activations = expected.len();

    let cache_dir = temp_root.join("cache");
    let storage_dir = temp_root.join("storage").join("User");
    for dir in [&cache_dir, &storage_dir] {
        if let Err(err) = fs::create_dir_all(dir) {
            state.host_report.start_error = Some(format!(
                "failed to create temporary directory {}: {err}",
                dir.display()
            ));
            return finish_runtime(state);
        }
    }

    let options = ExtensionHostOptions {
        extensions_dir: None,
        extensions_dirs: host_ext_dirs,
        workspace_root: Some(workspace_root.to_path_buf()),
        settings: Value::Object(serde_json::Map::new()),
        disabled_extensions: Vec::new(),
        storage_dir: Some(storage_dir),
        bun: None,
        cache_dir: Some(cache_dir),
        theme_kind: Some("dark".to_string()),
        workbench: !args.headless,
        env: Vec::new(),
    };

    let (tx, rx) = mpsc::channel::<ExtHostEvent>();
    let callback = Arc::new(move |event: ExtHostEvent| {
        let _ = tx.send(event);
    });
    let started = Instant::now();
    let host = match ExtensionHost::start(options, callback) {
        Ok(host) => host,
        Err(err) => {
            state.host_report.start_error = Some(err);
            return finish_runtime(state);
        }
    };
    state.host_report.started = true;
    state.host_report.spawned = true;
    state.host_report.pid = host.pid();

    let timeout_dur = Duration::from_secs(args.timeout_secs);
    let ready_deadline = started + timeout_dur;
    let mut ready_at: Option<Instant> = None;
    let mut observation_deadline: Option<Instant> = None;
    let mut last_event_at = Instant::now();

    loop {
        if state.host_report.exited_early {
            break;
        }
        let now = Instant::now();
        if let Some(ready_time) = ready_at {
            let pending = expected_pending(state.reports, expected, &state.terminal);
            if !pending {
                let min_at = ready_time + MIN_OBSERVATION_AFTER_READY;
                let quiet_at = last_event_at + EARLY_SETTLE;
                let settle_at = if min_at > quiet_at { min_at } else { quiet_at };
                if now >= settle_at {
                    break;
                }
            }
            if now >= observation_deadline.unwrap_or(ready_deadline) {
                state.host_report.activation_timed_out = true;
                break;
            }
        } else if now >= ready_deadline {
            state.host_report.ready_timed_out = true;
            break;
        }

        let deadline = observation_deadline.unwrap_or(ready_deadline);
        let mut wait = deadline.saturating_duration_since(now);
        if let Some(ready_time) = ready_at {
            let pending = expected_pending(state.reports, expected, &state.terminal);
            if !pending {
                let min_at = ready_time + MIN_OBSERVATION_AFTER_READY;
                let quiet_at = last_event_at + EARLY_SETTLE;
                let settle_at = if min_at > quiet_at { min_at } else { quiet_at };
                if settle_at > now {
                    wait = wait.min(settle_at - now);
                } else {
                    wait = Duration::from_millis(1);
                }
            } else {
                wait = wait.min(Duration::from_millis(250));
            }
        } else {
            wait = wait.min(Duration::from_millis(250));
        }
        if wait.is_zero() {
            wait = Duration::from_millis(1);
        }

        match rx.recv_timeout(wait) {
            Ok(event) => {
                last_event_at = Instant::now();
                let was_ready = state.host_report.ready;
                let effect = state.process_event(&host, event, docs, started, false);
                if !was_ready && state.host_report.ready {
                    let now = Instant::now();
                    ready_at = Some(now);
                    observation_deadline = Some(now + timeout_dur);
                    last_event_at = now;
                }
                if matches!(effect, ProcessEffect::Exited) {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if !state.host_report.exit_observed {
                    state.host_report.exited_early = true;
                    state.host_report.crashed = true;
                }
                break;
            }
        }
    }

    let observation_ms = ready_at
        .map(|time| time.elapsed().as_millis() as u64)
        .unwrap_or(0);
    state.host_report.observation_ms = observation_ms;

    if !state.host_report.exited_early && !state.host_report.exit_observed {
        host.shutdown();
        let shutdown_deadline = Instant::now() + SHUTDOWN_WAIT;
        loop {
            let now = Instant::now();
            if now >= shutdown_deadline {
                break;
            }
            let remaining = shutdown_deadline.saturating_duration_since(now);
            match rx.recv_timeout(remaining) {
                Ok(event) => {
                    let effect = state.process_event(&host, event, docs, started, true);
                    if matches!(effect, ProcessEffect::Exited) {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    if !state.host_report.exit_observed && !state.host_report.exited_early {
        state.host_report.shutdown_timed_out = true;
    }
    state.host_report.timed_out = state.host_report.ready_timed_out
        || state.host_report.activation_timed_out
        || state.host_report.shutdown_timed_out;

    finish_runtime(state)
}

// ---------------------------------------------------------------------------
// Finalization, summaries, failure categories, top errors
// ---------------------------------------------------------------------------

const MAX_CATEGORY_EXAMPLES: usize = 6;
const MAX_TOP_ERRORS: usize = 60;

fn push_evidence(report: &mut ExtensionReport, line: &str) {
    if report
        .activation_evidence
        .iter()
        .any(|existing| existing == line)
    {
        return;
    }
    if report.activation_evidence.len() < 32 {
        report.activation_evidence.push(line.to_string());
    }
}

fn failure_primary_line(report: &ExtensionReport) -> String {
    if let Some(stack) = report.activation_failure_stack.as_deref() {
        if let Some(line) = stack.lines().map(str::trim).find(|line| !line.is_empty()) {
            return line.to_string();
        }
    }
    report
        .errors
        .first()
        .cloned()
        .unwrap_or_else(|| "activation failed".to_string())
}

fn classify_runtime_error(text: &str) -> &'static str {
    let activation = classify_activation_failure(text);
    if activation == "activation:runtime-error" {
        let lower = text.to_ascii_lowercase();
        if [
            "econnrefused",
            "econnreset",
            "enotfound",
            "etimedout",
            "fetch failed",
            "socket hang up",
            "network error",
            "networkerror",
            "getaddrinfo",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
        {
            return "runtime:network";
        }
    }
    match activation {
        "activation:missing-or-broken-api" => "runtime:missing-or-broken-api",
        "activation:module-not-found" => "runtime:module-not-found",
        "activation:module-format-or-syntax" => "runtime:module-format-or-syntax",
        "activation:missing-file" => "runtime:missing-file",
        "activation:permission" => "runtime:permission",
        "activation:timeout" => "runtime:timeout",
        _ => "runtime:runtime-error",
    }
}

fn finalize_runtime_reports(
    args: &Args,
    host_report: &mut HostReport,
    reports: &mut Vec<ExtensionReport>,
    ready_commands: &[CommandContribution],
) {
    for report in reports.iter_mut() {
        let current = report.activation_status.clone();
        let status = if args.list_only {
            "untested".to_string()
        } else if matches!(current.as_str(), "activated" | "failed") {
            current
        } else if !host_report.spawned {
            "untested".to_string()
        } else if host_report.ready {
            if !report.listed_in_host {
                "not-listed".to_string()
            } else if report.expected_to_activate {
                if host_report.exited_early || host_report.crashed {
                    "host-exited".to_string()
                } else {
                    "pending-timeout".to_string()
                }
            } else {
                "inactive".to_string()
            }
        } else if host_report.exited_early || host_report.crashed {
            "host-exited".to_string()
        } else if host_report.ready_timed_out {
            "pending-timeout".to_string()
        } else {
            "untested".to_string()
        };
        report.activation_status = status.clone();
        match status.as_str() {
            "activated" => {
                if report.activation_evidence.is_empty() {
                    push_evidence(report, "host reports activated");
                }
            }
            "failed" => {
                if report.activation_evidence.is_empty() {
                    push_evidence(report, "host reported activation failure");
                }
            }
            "not-listed" => {
                push_evidence(report, "absent from host Ready extension list");
            }
            "inactive" => {
                push_evidence(
                    report,
                    "listed by host; no startup, workspaceContains, or triggered onLanguage event activated it",
                );
            }
            "pending-timeout" => {
                if args.list_only {
                    push_evidence(report, "not tested (--list-only)");
                } else if host_report.ready_timed_out && !host_report.ready {
                    push_evidence(report, "host did not emit Ready before timeout");
                } else {
                    push_evidence(
                        report,
                        "expected activation did not complete before timeout",
                    );
                }
            }
            "host-exited" => {
                push_evidence(report, "extension host exited before activation completed");
            }
            "untested" => {
                if args.list_only {
                    push_evidence(report, "not tested (--list-only)");
                } else if !host_report.spawned {
                    push_evidence(report, "not tested; extension host was not started");
                }
            }
            _ => {}
        }
    }

    let mut activated = 0usize;
    let mut failed = 0usize;
    let mut inactive = 0usize;
    let mut pending_timeout = 0usize;
    let mut not_listed = 0usize;
    for report in reports.iter() {
        match report.activation_status.as_str() {
            "activated" => activated += 1,
            "failed" => failed += 1,
            "inactive" => inactive += 1,
            "pending-timeout" => pending_timeout += 1,
            "not-listed" => not_listed += 1,
            _ => {}
        }
    }
    host_report.activated = activated;
    host_report.failed = failed;
    host_report.inactive = inactive;
    host_report.pending_timeout = pending_timeout;
    host_report.not_listed = not_listed;
    host_report.expected_activations = reports
        .iter()
        .filter(|report| report.expected_to_activate)
        .count();

    if host_report.ready {
        let mut by_extension: HashMap<String, BTreeSet<String>> = HashMap::new();
        for contribution in ready_commands {
            let command = contribution.command.trim();
            if command.is_empty() {
                continue;
            }
            let ext_id = contribution
                .extension
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            by_extension
                .entry(ext_id)
                .or_default()
                .insert(command.to_string());
        }
        for report in reports.iter_mut() {
            let key = report.id.trim().to_ascii_lowercase();
            let host_set = by_extension.remove(&key).unwrap_or_default();
            let contributed: BTreeSet<String> = report
                .commands_contributed
                .iter()
                .map(|command| command.trim().to_string())
                .filter(|command| !command.is_empty())
                .collect();
            report.host_commands = host_set.iter().cloned().collect();
            report.missing_host_commands = contributed.difference(&host_set).cloned().collect();
            report.extra_host_commands = host_set.difference(&contributed).cloned().collect();
        }
    }
}

fn compute_contribution_totals(
    reports: &[ExtensionReport],
    ready_extensions: &[ExtensionInfo],
    host_ready: bool,
) -> (HostContributionTotals, HostContributionTotals) {
    let mut static_totals = HostContributionTotals::default();
    for report in reports {
        let ui = &report.ui_contributions;
        static_totals.themes += ui.themes.len();
        static_totals.icon_themes += ui.icon_themes.len();
        static_totals.views += ui.views.len();
        static_totals.view_containers += ui.view_containers.len();
        static_totals.menus += report.contributes.menus;
        static_totals.keybindings += report.contributes.keybindings;
        static_totals.languages += ui.languages.len();
        static_totals.grammars += ui.grammars.len();
        static_totals.chat_participants += ui.chat_participants.len();
        static_totals.view_welcomes += report.contributes.views_welcome;
        static_totals.custom_editors += ui.custom_editors.len();
        static_totals.submenus += report.contributes.submenus;
        static_totals.icons += report.contributes.all.get("icons").copied().unwrap_or(0);
    }

    let mut host_totals = HostContributionTotals::default();
    if host_ready {
        for info in ready_extensions {
            host_totals.themes += info.themes.len();
            host_totals.icon_themes += info.icon_themes.len();
            host_totals.views += info.views.len();
            host_totals.view_containers += info.view_containers.len();
            host_totals.menus += info.menus.len();
            host_totals.keybindings += info.keybindings.len();
            host_totals.languages += info.languages.len();
            host_totals.grammars += info.grammars.len();
            host_totals.chat_participants += info.chat_participants.len();
            host_totals.view_welcomes += info.view_welcomes.len();
            host_totals.custom_editors += info.custom_editors.len();
            host_totals.submenus += info.submenus.len();
            host_totals.icons += info.icons.len();
        }
    }
    (static_totals, host_totals)
}

#[derive(Default)]
struct CategoryAcc {
    count: usize,
    extensions: BTreeSet<String>,
    examples: Vec<String>,
}

fn add_category(
    map: &mut BTreeMap<(String, String, String), CategoryAcc>,
    category: &str,
    source: &str,
    severity: &str,
    extension: Option<&str>,
    example: Option<&str>,
    amount: usize,
) {
    if amount == 0 {
        return;
    }
    let key = (
        source.to_string(),
        severity.to_string(),
        category.to_string(),
    );
    let acc = map.entry(key).or_default();
    acc.count = acc.count.saturating_add(amount);
    if let Some(ext) = extension.map(str::trim).filter(|ext| !ext.is_empty()) {
        acc.extensions.insert(ext.to_string());
    }
    if let Some(text) = example {
        let clean = truncate_chars(&one_line(text), 260);
        if !clean.is_empty()
            && acc.examples.len() < MAX_CATEGORY_EXAMPLES
            && !acc.examples.iter().any(|existing| existing == &clean)
        {
            acc.examples.push(clean);
        }
    }
}

fn severity_rank(severity: &str) -> u8 {
    match severity {
        "error" => 0,
        "warning" => 1,
        _ => 2,
    }
}

fn build_failure_categories(
    args: &Args,
    scan: &ScanResult,
    reports: &[ExtensionReport],
    host_report: &HostReport,
    notifications: &[NotificationSummary],
) -> Vec<CategorySummary> {
    let mut map: BTreeMap<(String, String, String), CategoryAcc> = BTreeMap::new();

    for missing in &scan.missing_manifests {
        add_category(
            &mut map,
            "manifest:missing-manifest",
            "manifest",
            "error",
            Some(&missing.folder_name),
            Some(&format!("{}: {}", missing.dir, missing.reason)),
            1,
        );
    }
    for problem in &scan.parse_errors {
        add_category(
            &mut map,
            "manifest:parse-error",
            "manifest",
            "error",
            Some(&problem.folder_name),
            Some(&format!("{}: {}", problem.package_json, problem.error)),
            1,
        );
    }
    for error in &scan.scan_errors {
        add_category(
            &mut map,
            "scan:directory-read-error",
            "scan",
            "error",
            None,
            Some(&format!("{}: {}", error.dir, error.error)),
            1,
        );
    }

    for report in reports {
        for issue in &report.manifest_validation.issues {
            let category = format!("manifest:{}", issue.code);
            let example = match issue.path.as_deref() {
                Some(path) if !path.is_empty() => format!("{path}: {}", issue.message),
                _ => issue.message.clone(),
            };
            add_category(
                &mut map,
                &category,
                "manifest",
                &issue.severity,
                Some(&report.id),
                Some(&example),
                1,
            );
        }

        if report.activation_status == "failed" {
            let text = report
                .activation_failure_stack
                .as_deref()
                .or_else(|| report.errors.first().map(String::as_str))
                .unwrap_or("activation failed");
            let category = classify_activation_failure(text);
            let primary = failure_primary_line(report);
            add_category(
                &mut map,
                category,
                "runtime",
                "error",
                Some(&report.id),
                Some(&primary),
                1,
            );
        } else {
            for error in &report.errors {
                let category = classify_runtime_error(error);
                add_category(
                    &mut map,
                    category,
                    "runtime",
                    "error",
                    Some(&report.id),
                    Some(error),
                    1,
                );
            }
        }

        if report.activation_status == "pending-timeout" {
            let detail = if report.trigger_reasons.is_empty() {
                "expected activation did not complete".to_string()
            } else {
                format!("pending triggers: {}", report.trigger_reasons.join("; "))
            };
            add_category(
                &mut map,
                "activation:pending-timeout",
                "runtime",
                "warning",
                Some(&report.id),
                Some(&detail),
                1,
            );
        }
    }

    for notification in notifications {
        if notification.level == "error" || notification.level == "warning" {
            let category = format!("{}:{}", notification.kind, notification.level);
            add_category(
                &mut map,
                &category,
                &notification.kind,
                &notification.level,
                notification.attributed_extension.as_deref(),
                Some(&notification.text),
                notification.count as usize,
            );
        }
    }

    if let Some(error) = &host_report.start_error {
        add_category(
            &mut map,
            "host:start-failed",
            "host",
            "error",
            None,
            Some(&format!("failed to start extension host: {error}")),
            1,
        );
    }
    if host_report.crashed || host_report.exited_early {
        let detail = match host_report.exit_code {
            Some(code) => format!("extension host exited before shutdown with code {code}"),
            None => "extension host exited or disconnected before shutdown".to_string(),
        };
        add_category(
            &mut map,
            "host:crashed-or-exited-early",
            "host",
            "error",
            None,
            Some(&detail),
            1,
        );
    }
    if host_report.ready_timed_out {
        add_category(
            &mut map,
            "host:ready-timeout",
            "host",
            "error",
            None,
            Some(&format!(
                "extension host did not emit Ready within {}s",
                args.timeout_secs
            )),
            1,
        );
    }
    if host_report.activation_timed_out {
        add_category(
            &mut map,
            "host:activation-timeout",
            "host",
            "error",
            None,
            Some(&format!(
                "expected activations were still pending after {}s",
                args.timeout_secs
            )),
            1,
        );
    }
    if host_report.shutdown_timed_out {
        add_category(
            &mut map,
            "host:shutdown-timeout",
            "host",
            "error",
            None,
            Some("extension host did not exit within the shutdown grace period"),
            1,
        );
    }

    for line in &host_report.unattributed_error_logs {
        add_category(
            &mut map,
            "runtime:unattributed-error",
            "runtime",
            "error",
            None,
            Some(line),
            1,
        );
    }

    let mut categories: Vec<CategorySummary> = map
        .into_iter()
        .map(|((source, severity, category), acc)| CategorySummary {
            category,
            source,
            severity,
            count: acc.count,
            extensions: acc.extensions.into_iter().collect(),
            examples: acc.examples,
        })
        .collect();
    categories.sort_by(|a, b| {
        severity_rank(&a.severity)
            .cmp(&severity_rank(&b.severity))
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| a.category.cmp(&b.category))
    });
    categories
}

#[derive(Default)]
struct TopAcc {
    category: String,
    by_extension: BTreeMap<String, usize>,
    unattributed: usize,
}

fn add_top_error(
    map: &mut BTreeMap<String, TopAcc>,
    key: &str,
    category: &str,
    extension: Option<&str>,
    amount: usize,
) {
    if key.is_empty() || amount == 0 {
        return;
    }
    let entry = map.entry(key.to_string()).or_insert_with(|| TopAcc {
        category: category.to_string(),
        by_extension: BTreeMap::new(),
        unattributed: 0,
    });
    if entry.category.is_empty() {
        entry.category = category.to_string();
    }
    if let Some(ext) = extension.map(str::trim).filter(|ext| !ext.is_empty()) {
        let slot = entry.by_extension.entry(ext.to_string()).or_insert(0);
        if amount > *slot {
            *slot = amount;
        }
    } else {
        entry.unattributed = entry.unattributed.saturating_add(amount);
    }
}

fn build_top_errors(
    reports: &[ExtensionReport],
    host_report: &HostReport,
    notifications: &[NotificationSummary],
) -> Vec<TopError> {
    let mut map: BTreeMap<String, TopAcc> = BTreeMap::new();

    for report in reports {
        let failed = report.activation_status == "failed";
        let mut local_keys: HashSet<String> = HashSet::new();
        for error in &report.errors {
            let key = truncate_chars(&one_line(error), 320);
            if key.is_empty() {
                continue;
            }
            local_keys.insert(key.clone());
            let category = if failed {
                classify_activation_failure(
                    report.activation_failure_stack.as_deref().unwrap_or(error),
                )
                .to_string()
            } else {
                classify_runtime_error(error).to_string()
            };
            add_top_error(&mut map, &key, &category, Some(&report.id), 1);
        }
        if failed {
            let primary = failure_primary_line(report);
            let key = truncate_chars(&one_line(&primary), 320);
            if !key.is_empty() && local_keys.insert(key.clone()) {
                let category = classify_activation_failure(
                    report
                        .activation_failure_stack
                        .as_deref()
                        .unwrap_or(&primary),
                )
                .to_string();
                add_top_error(&mut map, &key, &category, Some(&report.id), 1);
            }
        }
    }

    for notification in notifications {
        if notification.level != "error" {
            continue;
        }
        let key = truncate_chars(&one_line(&notification.text), 320);
        let category = format!("{}:error", notification.kind);
        add_top_error(
            &mut map,
            &key,
            &category,
            notification.attributed_extension.as_deref(),
            notification.count as usize,
        );
    }

    for line in &host_report.unattributed_error_logs {
        let key = truncate_chars(&one_line(line), 320);
        add_top_error(&mut map, &key, "runtime:unattributed-error", None, 1);
    }

    if let Some(error) = &host_report.start_error {
        let key = truncate_chars(
            &one_line(&format!("failed to start extension host: {error}")),
            320,
        );
        add_top_error(&mut map, &key, "host:start-failed", None, 1);
    }
    if host_report.crashed || host_report.exited_early {
        add_top_error(
            &mut map,
            "extension host crashed or exited before shutdown",
            "host:crashed-or-exited-early",
            None,
            1,
        );
    }
    if host_report.ready_timed_out {
        add_top_error(
            &mut map,
            "extension host did not emit Ready before timeout",
            "host:ready-timeout",
            None,
            1,
        );
    }
    if host_report.activation_timed_out {
        add_top_error(
            &mut map,
            "expected activations were still pending at timeout",
            "host:activation-timeout",
            None,
            1,
        );
    }
    if host_report.shutdown_timed_out {
        add_top_error(
            &mut map,
            "extension host did not exit after shutdown",
            "host:shutdown-timeout",
            None,
            1,
        );
    }

    let mut errors: Vec<TopError> = map
        .into_iter()
        .map(|(error, acc)| {
            let count = acc
                .unattributed
                .saturating_add(acc.by_extension.values().copied().sum::<usize>());
            TopError {
                error,
                category: acc.category,
                count,
                extensions: acc.by_extension.into_keys().collect(),
            }
        })
        .collect();
    errors.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| b.extensions.len().cmp(&a.extensions.len()))
            .then_with(|| a.category.cmp(&b.category))
            .then_with(|| a.error.cmp(&b.error))
    });
    errors.truncate(MAX_TOP_ERRORS);
    errors
}

fn build_summary(
    args: &Args,
    scan: &ScanResult,
    reports: &[ExtensionReport],
    host_report: &HostReport,
    notifications: &[NotificationSummary],
    static_contribution_totals: HostContributionTotals,
    host_contribution_totals: HostContributionTotals,
) -> SummaryReport {
    let mut seen_dirs: HashSet<String> = HashSet::new();
    let mut extensions_dirs_scanned = 0usize;
    for dir in &args.extensions_dirs {
        let abs = absolute_lexical(dir);
        let key = abs.to_string_lossy().into_owned();
        if seen_dirs.insert(key) && abs.is_dir() {
            extensions_dirs_scanned += 1;
        }
    }

    let manifests_missing = scan.missing_manifests.len();
    let parse_errors = scan.parse_errors.len();
    let manifests_found = scan
        .directories
        .iter()
        .filter(|dir| dir.status != "missing-manifest" && dir.status != "parse-error")
        .count();
    let duplicate_directories = scan
        .directories
        .iter()
        .filter(|dir| {
            dir.status == "duplicate-shadowed" || dir.status == "shadowed-standard-version"
        })
        .count();

    let mut with_main = 0usize;
    let mut with_browser = 0usize;
    let mut browser_only = 0usize;
    let mut declarative = 0usize;
    let mut missing_entry_files = 0usize;
    let mut manifest_error_extensions = 0usize;
    let mut manifest_warning_extensions = 0usize;
    let mut listed_by_host = 0usize;
    let mut activated = 0usize;
    let mut failed = 0usize;
    let mut inactive = 0usize;
    let mut pending_timeout = 0usize;
    let mut not_listed = 0usize;
    let mut host_exited = 0usize;
    let mut untested = 0usize;
    let mut commands_contributed = 0usize;
    let mut command_mismatches = 0usize;

    for report in reports {
        if report.main.is_some() {
            with_main += 1;
        }
        if report.browser.is_some() {
            with_browser += 1;
        }
        match report.kind.as_str() {
            "browser-only" => browser_only += 1,
            "declarative" => declarative += 1,
            _ => {}
        }
        if let Some(check) = &report.manifest_validation.main {
            if !check.exists {
                missing_entry_files += 1;
            }
        }
        if let Some(check) = &report.manifest_validation.browser {
            if !check.exists {
                missing_entry_files += 1;
            }
        }
        if report.manifest_validation.error_count > 0 {
            manifest_error_extensions += 1;
        }
        if report.manifest_validation.warning_count > 0 {
            manifest_warning_extensions += 1;
        }
        if report.listed_in_host {
            listed_by_host += 1;
        }
        match report.activation_status.as_str() {
            "activated" => activated += 1,
            "failed" => failed += 1,
            "inactive" => inactive += 1,
            "pending-timeout" => pending_timeout += 1,
            "not-listed" => not_listed += 1,
            "host-exited" => host_exited += 1,
            "untested" => untested += 1,
            _ => {}
        }
        commands_contributed += report.commands_contributed.len();
        if !report.missing_host_commands.is_empty() || !report.extra_host_commands.is_empty() {
            command_mismatches += 1;
        }
    }

    let mut notifications_seen = 0u64;
    let mut messages_seen = 0u64;
    for notification in notifications {
        if notification.kind == "message" {
            messages_seen = messages_seen.saturating_add(notification.count);
        } else {
            notifications_seen = notifications_seen.saturating_add(notification.count);
        }
    }

    let failure_categories =
        build_failure_categories(args, scan, reports, host_report, notifications);
    let top_errors = build_top_errors(reports, host_report, notifications);

    SummaryReport {
        extensions_dirs_scanned,
        directories: scan.directories.len(),
        manifests_found,
        manifests_missing,
        parse_errors,
        unique_extensions: scan.selected.len(),
        audited_extensions: reports.len(),
        duplicate_directories,
        with_main,
        with_browser,
        browser_only,
        declarative,
        missing_entry_files,
        manifest_error_extensions,
        manifest_warning_extensions,
        listed_by_host,
        activated,
        failed,
        inactive,
        pending_timeout,
        not_listed,
        host_exited,
        untested,
        commands_contributed,
        commands_advertised: host_report.ready_commands,
        command_mismatches,
        notifications_seen,
        messages_seen,
        host_ready: host_report.ready,
        host_crashed: host_report.crashed,
        host_timed_out: host_report.timed_out,
        static_contribution_totals,
        host_contribution_totals,
        failure_categories,
        top_errors,
    }
}

// ---------------------------------------------------------------------------
// Markdown rendering
// ---------------------------------------------------------------------------

fn md_cell(text: &str) -> String {
    one_line(text).replace('|', "\\|")
}

fn md_cell_trunc(text: &str, max_chars: usize) -> String {
    md_cell(&truncate_chars(text, max_chars))
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn join_limited(items: &[String], limit: usize) -> String {
    if items.is_empty() {
        return "—".to_string();
    }
    let shown = items
        .iter()
        .take(limit)
        .map(|item| md_cell(item))
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > limit {
        format!("{shown} … +{} more", items.len() - limit)
    } else {
        shown
    }
}

fn md_code_block(text: &str) -> String {
    let body = truncate_chars(text.trim(), 4000);
    let mut max_run = 0usize;
    let mut run = 0usize;
    for ch in body.chars() {
        if ch == '`' {
            run += 1;
            if run > max_run {
                max_run = run;
            }
        } else {
            run = 0;
        }
    }
    let fence = "`".repeat((max_run + 1).max(3));
    format!("{fence}text\n{body}\n{fence}")
}

fn status_priority(status: &str) -> u8 {
    match status {
        "failed" => 0,
        "pending-timeout" => 1,
        "host-exited" => 2,
        "not-listed" => 3,
        "activated" => 4,
        "inactive" => 5,
        "untested" => 6,
        _ => 7,
    }
}

fn contribution_rows(
    stat: &HostContributionTotals,
    host: &HostContributionTotals,
) -> Vec<(&'static str, usize, usize)> {
    vec![
        ("themes", stat.themes, host.themes),
        ("iconThemes", stat.icon_themes, host.icon_themes),
        ("views", stat.views, host.views),
        ("viewContainers", stat.view_containers, host.view_containers),
        ("menus", stat.menus, host.menus),
        ("keybindings", stat.keybindings, host.keybindings),
        ("languages", stat.languages, host.languages),
        ("grammars", stat.grammars, host.grammars),
        (
            "chatParticipants",
            stat.chat_participants,
            host.chat_participants,
        ),
        ("viewsWelcome", stat.view_welcomes, host.view_welcomes),
        ("customEditors", stat.custom_editors, host.custom_editors),
        ("submenus", stat.submenus, host.submenus),
        ("icons", stat.icons, host.icons),
    ]
}

fn render_markdown(report: &AuditReport) -> String {
    let mut out = String::new();
    let s = &report.summary;
    let h = &report.host;

    writeln!(out, "# Extension Host Audit Report\n").unwrap();
    writeln!(
        out,
        "- Generated: `{}` (unix {})",
        report.generated_at, report.generated_at_unix
    )
    .unwrap();
    writeln!(
        out,
        "- Tool: `{}` (schema {})",
        report.tool, report.schema_version
    )
    .unwrap();
    writeln!(
        out,
        "- Mode: {} | workbench={} | headless={} | timeout={}s | only={}",
        if report.mode.list_only {
            "list-only (static)"
        } else {
            "live host run"
        },
        report.mode.workbench,
        report.mode.headless,
        report.mode.timeout_seconds,
        if report.mode.only.is_empty() {
            "—".to_string()
        } else {
            report.mode.only.join(", ")
        }
    )
    .unwrap();
    writeln!(
        out,
        "- Extension directories: {}",
        report
            .mode
            .extensions_dirs
            .iter()
            .map(|dir| format!("`{dir}`"))
            .collect::<Vec<_>>()
            .join(", ")
    )
    .unwrap();
    writeln!(
        out,
        "- Workspace: `{}` ({})",
        report.mode.workspace,
        if report.mode.workspace_is_temporary {
            "temporary fixtures"
        } else {
            "custom workspace"
        }
    )
    .unwrap();
    writeln!(out, "- JSON report: `{}`", report.mode.out_json).unwrap();
    writeln!(out, "- Markdown report: `{}`\n", report.mode.out_markdown).unwrap();

    writeln!(out, "## Summary\n").unwrap();
    writeln!(out, "| Metric | Value |").unwrap();
    writeln!(out, "| --- | ---: |").unwrap();
    let summary_rows = [
        ("Extension dirs scanned", s.extensions_dirs_scanned),
        ("Directories discovered", s.directories),
        ("Manifests found", s.manifests_found),
        ("Manifests missing", s.manifests_missing),
        ("Manifest parse errors", s.parse_errors),
        ("Unique extension IDs", s.unique_extensions),
        ("Audited extensions", s.audited_extensions),
        ("Duplicate/shadowed directories", s.duplicate_directories),
        ("With main entry", s.with_main),
        ("With browser entry", s.with_browser),
        ("Browser-only", s.browser_only),
        ("Declarative (no entry)", s.declarative),
        ("Missing entry files", s.missing_entry_files),
        (
            "Extensions with manifest errors",
            s.manifest_error_extensions,
        ),
        (
            "Extensions with manifest warnings",
            s.manifest_warning_extensions,
        ),
        ("Listed by host Ready", s.listed_by_host),
        ("Activated", s.activated),
        ("Failed", s.failed),
        ("Inactive", s.inactive),
        ("Pending timeout", s.pending_timeout),
        ("Not listed", s.not_listed),
        ("Host exited", s.host_exited),
        ("Untested", s.untested),
        ("Commands contributed", s.commands_contributed),
        ("Commands advertised by host", s.commands_advertised),
        ("Extensions with command mismatches", s.command_mismatches),
        ("Notifications seen", s.notifications_seen as usize),
        ("Messages seen", s.messages_seen as usize),
    ];
    for (label, value) in summary_rows {
        writeln!(out, "| {label} | {value} |").unwrap();
    }
    writeln!(out).unwrap();

    writeln!(out, "### Activation status\n").unwrap();
    writeln!(out, "| Status | Count |").unwrap();
    writeln!(out, "| --- | ---: |").unwrap();
    for (status, count) in [
        ("activated", s.activated),
        ("failed", s.failed),
        ("inactive", s.inactive),
        ("pending-timeout", s.pending_timeout),
        ("not-listed", s.not_listed),
        ("host-exited", s.host_exited),
        ("untested", s.untested),
    ] {
        writeln!(out, "| {status} | {count} |").unwrap();
    }
    writeln!(out).unwrap();

    writeln!(out, "## Failure categories\n").unwrap();
    if s.failure_categories.is_empty() {
        writeln!(
            out,
            "No failures, warnings, or runtime errors were recorded.\n"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "| Severity | Category | Source | Count | Extensions | Examples |"
        )
        .unwrap();
        writeln!(out, "| --- | --- | --- | ---: | --- | --- |").unwrap();
        for cat in &s.failure_categories {
            let exts = join_limited(&cat.extensions, 6);
            let ex = if cat.examples.is_empty() {
                "—".to_string()
            } else {
                cat.examples
                    .iter()
                    .take(2)
                    .map(|e| md_cell_trunc(e, 180))
                    .collect::<Vec<_>>()
                    .join(" · ")
            };
            writeln!(
                out,
                "| {} | `{}` | {} | {} | {} | {} |",
                md_cell(&cat.severity),
                md_cell(&cat.category),
                md_cell(&cat.source),
                cat.count,
                exts,
                ex
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }

    writeln!(out, "## Top errors and culprits\n").unwrap();
    if s.top_errors.is_empty() {
        writeln!(out, "No errors were recorded.\n").unwrap();
    } else {
        writeln!(out, "| Count | Category | Culprits | Error |").unwrap();
        writeln!(out, "| ---: | --- | --- | --- |").unwrap();
        for error in s.top_errors.iter().take(30) {
            let culprits = if error.extensions.is_empty() {
                "host / unattributed".to_string()
            } else {
                join_limited(&error.extensions, 5)
            };
            writeln!(
                out,
                "| {} | `{}` | {} | {} |",
                error.count,
                md_cell(&error.category),
                culprits,
                md_cell_trunc(&error.error, 220)
            )
            .unwrap();
        }
        if s.top_errors.len() > 30 {
            writeln!(
                out,
                "\n_Showing top 30 of {} errors; full list is in the JSON report._",
                s.top_errors.len()
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }

    writeln!(out, "## Failed activations\n").unwrap();
    let failed_exts: Vec<&ExtensionReport> = report
        .extensions
        .iter()
        .filter(|r| r.activation_status == "failed")
        .collect();
    if failed_exts.is_empty() {
        writeln!(out, "No extensions failed to activate during the audit.\n").unwrap();
    } else {
        for r in failed_exts {
            let primary = failure_primary_line(r);
            let category = classify_activation_failure(
                r.activation_failure_stack.as_deref().unwrap_or(&primary),
            );
            writeln!(out, "### `{}` {}\n", md_cell(&r.id), md_cell(&r.version)).unwrap();
            writeln!(out, "- Category: `{}`", category).unwrap();
            writeln!(out, "- Directory: `{}`", r.dir).unwrap();
            writeln!(out, "- Failure: {}", md_cell_trunc(&primary, 500)).unwrap();
            if !r.trigger_reasons.is_empty() {
                writeln!(out, "- Triggers: {}", join_limited(&r.trigger_reasons, 6)).unwrap();
            }
            if let Some(stack) = &r.activation_failure_stack {
                writeln!(out, "\n{}\n", md_code_block(stack)).unwrap();
            } else if !r.errors.is_empty() {
                writeln!(out).unwrap();
                for error in &r.errors {
                    writeln!(out, "- {}", md_cell_trunc(error, 500)).unwrap();
                }
                writeln!(out).unwrap();
            }
        }
    }

    writeln!(out, "## Missing entry files\n").unwrap();
    let mut missing_entries: Vec<(&ExtensionReport, &str, &EntryCheck)> = Vec::new();
    for r in &report.extensions {
        if let Some(check) = &r.manifest_validation.main {
            if !check.exists {
                missing_entries.push((r, "main", check));
            }
        }
        if let Some(check) = &r.manifest_validation.browser {
            if !check.exists {
                missing_entries.push((r, "browser", check));
            }
        }
    }
    if missing_entries.is_empty() {
        writeln!(out, "No missing main/browser entry files.\n").unwrap();
    } else {
        writeln!(out, "| Extension | Field | Requested | Resolution |").unwrap();
        writeln!(out, "| --- | --- | --- | --- |").unwrap();
        for (r, field, check) in missing_entries {
            writeln!(
                out,
                "| `{}` {} | {} | `{}` | {} |",
                md_cell(&r.id),
                md_cell(&r.version),
                field,
                md_cell_trunc(&check.requested, 160),
                md_cell_trunc(&check.resolution, 260)
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }

    writeln!(out, "## Manifest validation\n").unwrap();
    if !report.missing_manifests.is_empty() {
        writeln!(out, "### Missing package.json\n").unwrap();
        for missing in &report.missing_manifests {
            writeln!(
                out,
                "- `{}` — {}",
                md_cell(&missing.folder_name),
                md_cell(&format!("{} ({})", missing.dir, missing.reason))
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }
    if !report.parse_errors.is_empty() {
        writeln!(out, "### Manifest parse errors\n").unwrap();
        for problem in &report.parse_errors {
            writeln!(
                out,
                "- `{}` — {}: {}",
                md_cell(&problem.folder_name),
                md_cell(&problem.package_json),
                md_cell_trunc(&problem.error, 300)
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }
    if !report.scan_errors.is_empty() {
        writeln!(out, "### Directory scan errors\n").unwrap();
        for error in &report.scan_errors {
            writeln!(
                out,
                "- `{}` — {}",
                md_cell(&error.dir),
                md_cell_trunc(&error.error, 300)
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }
    let error_exts: Vec<&ExtensionReport> = report
        .extensions
        .iter()
        .filter(|r| r.manifest_validation.error_count > 0)
        .collect();
    if error_exts.is_empty() {
        writeln!(
            out,
            "No manifest validation errors in selected extensions.\n"
        )
        .unwrap();
    } else {
        writeln!(out, "### Manifest errors by extension\n").unwrap();
        writeln!(out, "| Extension | Version | Errors | Issues |").unwrap();
        writeln!(out, "| --- | --- | ---: | --- |").unwrap();
        for r in error_exts {
            let issues = r
                .manifest_validation
                .issues
                .iter()
                .filter(|issue| issue.severity == "error")
                .map(|issue| {
                    let path = issue
                        .path
                        .as_deref()
                        .filter(|p| !p.is_empty())
                        .map(|p| format!("{p}: "))
                        .unwrap_or_default();
                    format!("{}: {}{}", issue.code, path, issue.message)
                })
                .collect::<Vec<_>>()
                .join("; ");
            writeln!(
                out,
                "| `{}` | {} | {} | {} |",
                md_cell(&r.id),
                md_cell(&r.version),
                r.manifest_validation.error_count,
                md_cell_trunc(&issues, 400)
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }
    let warning_exts = s
        .failure_categories
        .iter()
        .filter(|cat| cat.source == "manifest" && cat.severity == "warning")
        .count();
    writeln!(
        out,
        "Manifest warning extensions: {} across {} warning category/categories (see Failure categories and per-extension `manifestValidation` in JSON).\n",
        s.manifest_warning_extensions, warning_exts
    )
    .unwrap();

    writeln!(out, "## Commands\n").unwrap();
    writeln!(
        out,
        "- Contributed by audited manifests: {}",
        s.commands_contributed
    )
    .unwrap();
    writeln!(out, "- Advertised by host Ready: {}", s.commands_advertised).unwrap();
    writeln!(
        out,
        "- Extensions with command mismatches: {}",
        s.command_mismatches
    )
    .unwrap();
    let mismatched: Vec<&ExtensionReport> = report
        .extensions
        .iter()
        .filter(|r| !r.missing_host_commands.is_empty() || !r.extra_host_commands.is_empty())
        .collect();
    if !h.ready {
        writeln!(
            out,
            "\nCommand comparison unavailable: host Ready was not observed (list-only or host did not start).\n"
        )
        .unwrap();
    } else if mismatched.is_empty() {
        writeln!(
            out,
            "\nAll contributed commands of audited extensions were present in the host Ready command list.\n"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "\n| Extension | Contributed | Host advertised | Missing from host | Extra in host |"
        )
        .unwrap();
        writeln!(out, "| --- | ---: | ---: | --- | --- |").unwrap();
        for r in mismatched {
            writeln!(
                out,
                "| `{}` {} | {} | {} | {} | {} |",
                md_cell(&r.id),
                md_cell(&r.version),
                r.commands_contributed.len(),
                r.host_commands.len(),
                join_limited(&r.missing_host_commands, 5),
                join_limited(&r.extra_host_commands, 5)
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }

    writeln!(out, "## Notifications and UI prompts\n").unwrap();
    if report.notifications.is_empty() {
        writeln!(out, "No notification or message events were observed.\n").unwrap();
    } else {
        writeln!(
            out,
            "Top notifications/messages ({} distinct; {} notifications, {} messages seen):\n",
            report.notifications.len(),
            s.notifications_seen,
            s.messages_seen
        )
        .unwrap();
        writeln!(
            out,
            "| Count | Level | Kind | Attributed extension | Text |"
        )
        .unwrap();
        writeln!(out, "| ---: | --- | --- | --- | --- |").unwrap();
        for notification in report.notifications.iter().take(25) {
            writeln!(
                out,
                "| {} | {} | {} | {} | {} |",
                notification.count,
                md_cell(&notification.level),
                md_cell(&notification.kind),
                notification
                    .attributed_extension
                    .as_deref()
                    .map(md_cell)
                    .unwrap_or_else(|| "_(unattributed)_".to_string()),
                md_cell_trunc(&notification.text, 300)
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }
    if h.observed_prompts.is_empty() {
        writeln!(out, "No UI prompts were observed.\n").unwrap();
    } else {
        writeln!(out, "Observed UI prompts (top 25):\n").unwrap();
        writeln!(
            out,
            "| Count | Kind | Attributed extension | Title | Detail |"
        )
        .unwrap();
        writeln!(out, "| ---: | --- | --- | --- | --- |").unwrap();
        for prompt in h.observed_prompts.iter().take(25) {
            writeln!(
                out,
                "| {} | {} | {} | {} | {} |",
                prompt.count,
                md_cell(&prompt.kind),
                prompt
                    .attributed_extension
                    .as_deref()
                    .map(md_cell)
                    .unwrap_or_else(|| "_(unattributed)_".to_string()),
                md_cell_trunc(&prompt.title, 120),
                md_cell_trunc(&prompt.detail, 220)
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }

    writeln!(out, "## Host runtime\n").unwrap();
    writeln!(out, "| Field | Value |").unwrap();
    writeln!(out, "| --- | --- |").unwrap();
    let runtime_rows = [
        ("ready", yes_no(h.ready).to_string()),
        (
            "ready ms",
            h.ready_ms
                .map(|v| v.to_string())
                .unwrap_or_else(|| "—".to_string()),
        ),
        ("observation ms", h.observation_ms.to_string()),
        ("listed extensions", h.listed_extensions.to_string()),
        ("ready commands", h.ready_commands.to_string()),
        ("expected activations", h.expected_activations.to_string()),
        ("activated", h.activated.to_string()),
        ("failed", h.failed.to_string()),
        ("inactive", h.inactive.to_string()),
        ("pending timeout", h.pending_timeout.to_string()),
        ("not listed", h.not_listed.to_string()),
        (
            "spawned / started",
            format!("{} / {}", yes_no(h.spawned), yes_no(h.started)),
        ),
        (
            "pid",
            h.pid
                .map(|v| v.to_string())
                .unwrap_or_else(|| "—".to_string()),
        ),
        ("workbench", yes_no(h.workbench).to_string()),
        (
            "crashed / exited early",
            format!("{} / {}", yes_no(h.crashed), yes_no(h.exited_early)),
        ),
        ("ready timed out", yes_no(h.ready_timed_out).to_string()),
        (
            "activation timed out",
            yes_no(h.activation_timed_out).to_string(),
        ),
        (
            "shutdown timed out",
            yes_no(h.shutdown_timed_out).to_string(),
        ),
        (
            "exit code",
            h.exit_code
                .map(|v| v.to_string())
                .unwrap_or_else(|| "—".to_string()),
        ),
        (
            "shutdown exit code",
            h.shutdown_exit_code
                .map(|v| v.to_string())
                .unwrap_or_else(|| "—".to_string()),
        ),
        (
            "start error",
            h.start_error.clone().unwrap_or_else(|| "—".to_string()),
        ),
        ("workspace", h.workspace.clone()),
        (
            "temp dir",
            h.temp_dir.clone().unwrap_or_else(|| "—".to_string()),
        ),
        ("logs dropped", h.logs_dropped.to_string()),
        ("notifications dropped", h.notifications_dropped.to_string()),
        ("prompts dropped", h.prompts_dropped.to_string()),
    ];
    for (label, value) in runtime_rows {
        writeln!(out, "| {} | {} |", label, md_cell_trunc(&value, 400)).unwrap();
    }
    writeln!(out).unwrap();

    if !h.event_counts.is_empty() {
        writeln!(out, "### Host event counts\n").unwrap();
        writeln!(out, "| Event | Count |").unwrap();
        writeln!(out, "| --- | ---: |").unwrap();
        for (name, count) in &h.event_counts {
            writeln!(out, "| {} | {} |", md_cell(name), count).unwrap();
        }
        writeln!(out).unwrap();
    }
    if !h.request_ack_counts.is_empty() {
        writeln!(out, "### Host request acknowledgements\n").unwrap();
        writeln!(out, "| Request | Count |").unwrap();
        writeln!(out, "| --- | ---: |").unwrap();
        for (name, count) in &h.request_ack_counts {
            writeln!(out, "| {} | {} |", md_cell(name), count).unwrap();
        }
        writeln!(out).unwrap();
    }
    if !h.output_channels.is_empty() {
        writeln!(out, "### Output channels\n").unwrap();
        writeln!(out, "| Channel | Events | Bytes | Sample |").unwrap();
        writeln!(out, "| --- | ---: | ---: | --- |").unwrap();
        for channel in h.output_channels.iter().take(20) {
            writeln!(
                out,
                "| {} | {} | {} | {} |",
                md_cell(&channel.channel),
                channel.events,
                channel.bytes,
                md_cell_trunc(&channel.sample, 200)
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }
    if !h.unattributed_error_logs.is_empty() {
        writeln!(out, "### Unattributed error logs\n").unwrap();
        for line in h.unattributed_error_logs.iter().take(30) {
            writeln!(out, "- {}", md_cell_trunc(line, 400)).unwrap();
        }
        writeln!(out).unwrap();
    }

    writeln!(out, "## Notable UI contributions\n").unwrap();
    writeln!(
        out,
        "| Contribution | Static manifests | Host Ready | Difference |"
    )
    .unwrap();
    writeln!(out, "| --- | ---: | ---: | ---: |").unwrap();
    for (label, stat, host) in
        contribution_rows(&s.static_contribution_totals, &s.host_contribution_totals)
    {
        let diff = host as i64 - stat as i64;
        writeln!(out, "| {label} | {stat} | {host} | {diff:+} |").unwrap();
    }
    writeln!(out).unwrap();

    let mut ui_scores: Vec<(usize, usize)> = report
        .extensions
        .iter()
        .enumerate()
        .map(|(idx, r)| {
            let score = r.ui_contributions.commands.len()
                + r.ui_contributions.views.len()
                + r.ui_contributions.view_containers.len()
                + r.ui_contributions.themes.len()
                + r.ui_contributions.icon_themes.len()
                + r.ui_contributions.languages.len()
                + r.ui_contributions.grammars.len()
                + r.ui_contributions.custom_editors.len()
                + r.ui_contributions.chat_participants.len()
                + r.contributes.menus
                + r.contributes.keybindings;
            (idx, score)
        })
        .filter(|(_, score)| *score > 0)
        .collect();
    ui_scores.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| report.extensions[a.0].id.cmp(&report.extensions[b.0].id))
    });
    if !ui_scores.is_empty() {
        writeln!(out, "### Top extensions by UI contribution count\n").unwrap();
        writeln!(
            out,
            "| Extension | Commands | Views | Containers | Themes | Icon themes | Langs | Grammars | Custom editors | Chat | Menus | Keys |"
        )
        .unwrap();
        writeln!(
            out,
            "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
        )
        .unwrap();
        for (idx, _) in ui_scores.iter().take(20) {
            let r = &report.extensions[*idx];
            let ui = &r.ui_contributions;
            writeln!(
                out,
                "| `{}` {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
                md_cell(&r.id),
                md_cell(&r.version),
                ui.commands.len(),
                ui.views.len(),
                ui.view_containers.len(),
                ui.themes.len(),
                ui.icon_themes.len(),
                ui.languages.len(),
                ui.grammars.len(),
                ui.custom_editors.len(),
                ui.chat_participants.len(),
                r.contributes.menus,
                r.contributes.keybindings
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }

    writeln!(out, "### Theme and icon-theme contributors\n").unwrap();
    let mut theme_exts: Vec<&ExtensionReport> = report
        .extensions
        .iter()
        .filter(|r| {
            !r.ui_contributions.themes.is_empty() || !r.ui_contributions.icon_themes.is_empty()
        })
        .collect();
    theme_exts.sort_by(|a, b| {
        (b.ui_contributions.themes.len() + b.ui_contributions.icon_themes.len())
            .cmp(&(a.ui_contributions.themes.len() + a.ui_contributions.icon_themes.len()))
            .then_with(|| a.id.cmp(&b.id))
    });
    if theme_exts.is_empty() {
        writeln!(out, "None.\n").unwrap();
    } else {
        writeln!(
            out,
            "| Extension | Themes | Icon themes | Labels / missing files |"
        )
        .unwrap();
        writeln!(out, "| --- | ---: | ---: | --- |").unwrap();
        for r in theme_exts.iter().take(25) {
            let mut labels: Vec<String> = r
                .ui_contributions
                .themes
                .iter()
                .map(|theme| {
                    format!(
                        "{}{}",
                        theme.label.as_deref().unwrap_or("(unlabeled)"),
                        if theme.exists { "" } else { " [missing]" }
                    )
                })
                .collect();
            labels.extend(r.ui_contributions.icon_themes.iter().map(|theme| {
                format!(
                    "icon:{} {}{}",
                    theme.label.as_deref().unwrap_or("(unlabeled)"),
                    theme.path,
                    if theme.exists { "" } else { " [missing]" }
                )
            }));
            writeln!(
                out,
                "| `{}` {} | {} | {} | {} |",
                md_cell(&r.id),
                md_cell(&r.version),
                r.ui_contributions.themes.len(),
                r.ui_contributions.icon_themes.len(),
                join_limited(&labels, 4)
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }

    writeln!(
        out,
        "### View, container, custom editor, and chat contributors\n"
    )
    .unwrap();
    let mut structural_exts: Vec<&ExtensionReport> = report
        .extensions
        .iter()
        .filter(|r| {
            !r.ui_contributions.views.is_empty()
                || !r.ui_contributions.view_containers.is_empty()
                || !r.ui_contributions.custom_editors.is_empty()
                || !r.ui_contributions.chat_participants.is_empty()
                || !r.ui_contributions.webview_views.is_empty()
        })
        .collect();
    structural_exts.sort_by_key(|r| {
        std::cmp::Reverse(
            r.ui_contributions.views.len()
                + r.ui_contributions.view_containers.len()
                + r.ui_contributions.custom_editors.len()
                + r.ui_contributions.chat_participants.len(),
        )
    });
    if structural_exts.is_empty() {
        writeln!(out, "None.\n").unwrap();
    } else {
        writeln!(
            out,
            "| Extension | Containers | Views | Webviews | Custom editors | Chat participants |"
        )
        .unwrap();
        writeln!(out, "| --- | --- | --- | --- | --- | --- |").unwrap();
        for r in structural_exts.iter().take(25) {
            let ui = &r.ui_contributions;
            let containers = ui
                .view_containers
                .iter()
                .map(|c| format!("{}@{}:{}", c.id, c.location, c.title))
                .collect::<Vec<_>>();
            let views = ui
                .views
                .iter()
                .map(|v| format!("{}/{}:{}", v.container, v.id, v.name))
                .collect::<Vec<_>>();
            let editors = ui
                .custom_editors
                .iter()
                .map(|e| format!("{}:{}", e.view_type, e.display_name))
                .collect::<Vec<_>>();
            writeln!(
                out,
                "| `{}` {} | {} | {} | {} | {} | {} |",
                md_cell(&r.id),
                md_cell(&r.version),
                join_limited(&containers, 3),
                join_limited(&views, 4),
                join_limited(&ui.webview_views, 3),
                join_limited(&editors, 3),
                join_limited(&ui.chat_participants, 3)
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }

    let mut missing_assets: Vec<(&ExtensionReport, String, String)> = Vec::new();
    for r in &report.extensions {
        for theme in &r.ui_contributions.themes {
            if !theme.exists {
                missing_assets.push((
                    r,
                    "theme".to_string(),
                    format!("{} ({})", theme.label.as_deref().unwrap_or(""), theme.path),
                ));
            }
        }
        for theme in &r.ui_contributions.icon_themes {
            if !theme.exists {
                missing_assets.push((
                    r,
                    "iconTheme".to_string(),
                    format!("{} ({})", theme.label.as_deref().unwrap_or(""), theme.path),
                ));
            }
        }
        for grammar in &r.ui_contributions.grammars {
            if !grammar.exists {
                missing_assets.push((
                    r,
                    "grammar".to_string(),
                    format!(
                        "{} ({})",
                        grammar.scope.as_deref().unwrap_or(""),
                        grammar.path
                    ),
                ));
            }
        }
    }
    if !missing_assets.is_empty() {
        writeln!(out, "### Missing referenced theme/grammar assets\n").unwrap();
        for (r, kind, detail) in missing_assets.iter().take(40) {
            writeln!(
                out,
                "- `{}`: {} {}",
                md_cell(&r.id),
                kind,
                md_cell_trunc(detail, 240)
            )
            .unwrap();
        }
        if missing_assets.len() > 40 {
            writeln!(
                out,
                "\n_… {} more missing assets in JSON._",
                missing_assets.len() - 40
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }

    writeln!(out, "## Duplicate and shadowed directories\n").unwrap();
    let shadowed: Vec<&DirectoryRecord> = report
        .directories
        .iter()
        .filter(|d| {
            d.status == "duplicate-shadowed"
                || d.status == "shadowed-standard-version"
                || d.status == "unselected"
        })
        .collect();
    if shadowed.is_empty() {
        writeln!(out, "None.\n").unwrap();
    } else {
        writeln!(out, "| Status | Folder | ID | Version | Reason |").unwrap();
        writeln!(out, "| --- | --- | --- | --- | --- |").unwrap();
        for d in shadowed {
            writeln!(
                out,
                "| {} | `{}` | {} | {} | {} |",
                md_cell(&d.status),
                md_cell(&d.folder_name),
                d.id.as_deref()
                    .map(md_cell)
                    .unwrap_or_else(|| "—".to_string()),
                d.version
                    .as_deref()
                    .map(md_cell)
                    .unwrap_or_else(|| "—".to_string()),
                d.reason
                    .as_deref()
                    .map(|r| md_cell_trunc(r, 220))
                    .unwrap_or_else(|| "—".to_string())
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }

    writeln!(out, "## Extension results\n").unwrap();
    let mut order: Vec<usize> = (0..report.extensions.len()).collect();
    order.sort_by(|a, b| {
        let left = &report.extensions[*a];
        let right = &report.extensions[*b];
        status_priority(&left.activation_status)
            .cmp(&status_priority(&right.activation_status))
            .then_with(|| left.id.to_lowercase().cmp(&right.id.to_lowercase()))
    });
    if order.is_empty() {
        writeln!(out, "No extensions matched the audit selection.\n").unwrap();
    } else {
        writeln!(
            out,
            "| Status | Extension | Version | Kind | Listed | Commands (contrib/host) | Errors | Notifs | Notes |"
        )
        .unwrap();
        writeln!(
            out,
            "| --- | --- | --- | --- | --- | --- | ---: | ---: | --- |"
        )
        .unwrap();
        for idx in order {
            let r = &report.extensions[idx];
            let notif_count: u64 = r.notifications.iter().map(|n| n.count).sum();
            let mut notes: Vec<String> = Vec::new();
            match r.activation_status.as_str() {
                "failed" => {
                    notes.push(format!(
                        "{}: {}",
                        classify_activation_failure(
                            r.activation_failure_stack.as_deref().unwrap_or_else(|| r
                                .errors
                                .first()
                                .map(String::as_str)
                                .unwrap_or(""))
                        ),
                        truncate_chars(&failure_primary_line(r), 140)
                    ));
                }
                "pending-timeout" => {
                    if r.trigger_reasons.is_empty() {
                        notes.push("expected trigger pending".to_string());
                    } else {
                        notes.push(format!(
                            "pending: {}",
                            r.trigger_reasons
                                .iter()
                                .take(2)
                                .cloned()
                                .collect::<Vec<_>>()
                                .join("; ")
                        ));
                    }
                }
                "not-listed" => notes.push("not in host Ready".to_string()),
                "untested" => notes.push(if report.mode.list_only {
                    "list-only".to_string()
                } else {
                    "host not run".to_string()
                }),
                "inactive" => {
                    if r.trigger_reasons.is_empty() {
                        notes.push(format!(
                            "not triggered ({} effective events)",
                            r.activation_events.effective.len()
                        ));
                    } else {
                        notes.push(format!(
                            "not triggered: {}",
                            r.trigger_reasons
                                .iter()
                                .take(1)
                                .cloned()
                                .collect::<Vec<_>>()
                                .join("")
                        ));
                    }
                }
                "activated" => {
                    if !r.trigger_reasons.is_empty() {
                        notes.push(truncate_chars(&r.trigger_reasons[0], 100));
                    }
                }
                _ => {}
            }
            if r.kind == "browser-only" {
                notes.push("browser-only".to_string());
            }
            if !r.missing_host_commands.is_empty() {
                notes.push(format!(
                    "{} missing host cmd(s)",
                    r.missing_host_commands.len()
                ));
            }
            if !r.extra_host_commands.is_empty() {
                notes.push(format!("{} extra host cmd(s)", r.extra_host_commands.len()));
            }
            if r.manifest_validation.error_count > 0 {
                notes.push(format!(
                    "{} manifest error(s)",
                    r.manifest_validation.error_count
                ));
            }
            writeln!(
                out,
                "| {} | `{}` | {} | {} | {} | {}/{} | {} | {} | {} |",
                r.activation_status,
                md_cell(&r.id),
                md_cell(&r.version),
                r.kind,
                yes_no(r.listed_in_host),
                r.commands_contributed.len(),
                r.host_commands.len(),
                r.errors.len(),
                notif_count,
                if notes.is_empty() {
                    "—".to_string()
                } else {
                    md_cell_trunc(&notes.join("; "), 260)
                }
            )
            .unwrap();
        }
        writeln!(out).unwrap();
    }

    writeln!(out, "### Status legend\n").unwrap();
    writeln!(
        out,
        "- **activated**: host logged activation success (or extension had no main and was marked active).\n\
         - **failed**: host logged activation failure / sent `extensionFailed`.\n\
         - **inactive**: listed by host, but no audit trigger (startup, `workspaceContains`, triggered `onLanguage`) matched it.\n\
         - **pending-timeout**: expected trigger matched, but activation did not complete before timeout or host exit.\n\
         - **not-listed**: absent from host Ready extension list.\n\
         - **host-exited**: host crashed or exited before activation outcome.\n\
         - **untested**: list-only mode or host was not started."
    )
    .unwrap();
    if let Some(kept) = &report.temp_dir_kept {
        writeln!(out, "\nTemporary directory kept: `{kept}`").unwrap();
    }
    out
}

fn concise_summary(report: &AuditReport) -> String {
    let s = &report.summary;
    let h = &report.host;
    let mut out = String::new();
    let mode = if report.mode.list_only {
        "list-only"
    } else if report.mode.headless {
        "live host, headless"
    } else {
        "live host, workbench"
    };
    writeln!(out, "ext-audit summary ({mode}):").unwrap();
    writeln!(
        out,
        "  discovered: {} dir(s), {} manifests ({} missing, {} parse errors), {} unique ids, {} audited, {} duplicate dirs",
        s.extensions_dirs_scanned,
        s.manifests_found,
        s.manifests_missing,
        s.parse_errors,
        s.unique_extensions,
        s.audited_extensions,
        s.duplicate_directories
    )
    .unwrap();
    if report.mode.list_only {
        writeln!(out, "  host: not run (--list-only)").unwrap();
    } else {
        writeln!(
            out,
            "  host: ready={} listed={} activated={} failed={} inactive={} pending={} not-listed={} host-exited={} untested={} crashed={} timedOut={} readyMs={}",
            yes_no(h.ready),
            s.listed_by_host,
            s.activated,
            s.failed,
            s.inactive,
            s.pending_timeout,
            s.not_listed,
            s.host_exited,
            s.untested,
            yes_no(h.crashed),
            yes_no(h.timed_out),
            h.ready_ms.map(|v| v.to_string()).unwrap_or_else(|| "—".to_string())
        )
        .unwrap();
    }
    writeln!(
        out,
        "  manifest: missingEntryFiles={} errorExts={} warningExts={}",
        s.missing_entry_files, s.manifest_error_extensions, s.manifest_warning_extensions
    )
    .unwrap();
    writeln!(
        out,
        "  commands: contributed={} advertised={} mismatchedExts={}",
        s.commands_contributed, s.commands_advertised, s.command_mismatches
    )
    .unwrap();
    if let Some(error) = &h.start_error {
        writeln!(
            out,
            "  host start error: {}",
            truncate_chars(&one_line(error), 200)
        )
        .unwrap();
    }
    if s.top_errors.is_empty() {
        writeln!(out, "  top errors: none").unwrap();
    } else {
        writeln!(out, "  top errors:").unwrap();
        for error in s.top_errors.iter().take(5) {
            let culprits = if error.extensions.is_empty() {
                "host/unattributed".to_string()
            } else {
                error
                    .extensions
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            writeln!(
                out,
                "    - [{}] {}: {} ({})",
                error.count,
                error.category,
                truncate_chars(&one_line(&error.error), 140),
                culprits
            )
            .unwrap();
        }
    }
    if let Some(notification) = report.notifications.first() {
        writeln!(
            out,
            "  top notification: [{} x{}] {} ({})",
            notification.level,
            notification.count,
            truncate_chars(&one_line(&notification.text), 140),
            notification
                .attributed_extension
                .as_deref()
                .unwrap_or("unattributed")
        )
        .unwrap();
    }
    if let Some(kept) = &report.temp_dir_kept {
        writeln!(out, "  temp dir kept: {kept}").unwrap();
    }
    writeln!(
        out,
        "  reports: json={} markdown={}",
        report.mode.out_json, report.mode.out_markdown
    )
    .unwrap();
    out
}

// ---------------------------------------------------------------------------
// Main / report writing
// ---------------------------------------------------------------------------

fn write_report_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create report directory {}: {err}",
                    parent.display()
                )
            })?;
        }
    }
    fs::write(path, content)
        .map_err(|err| format!("failed to write report {}: {err}", path.display()))
}

#[cfg(unix)]
fn symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn symlink_dir(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "directory symlink staging is only implemented on Unix",
    ))
}

fn run(args: Args) -> Result<(), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let now_secs = now.as_secs();
    let generated_at = format_unix_utc(now_secs);

    let extensions_dirs: Vec<PathBuf> = args
        .extensions_dirs
        .iter()
        .map(|dir| absolute_lexical(dir))
        .collect();
    if args.verbose {
        eprintln!(
            "[ext-audit] scanning {} extension directory path(s)",
            extensions_dirs.len()
        );
    }
    let scan = scan_extensions(&extensions_dirs);
    let total_unique = scan.selected.len();
    let mut reports: Vec<ExtensionReport> = scan
        .selected
        .iter()
        .filter(|record| matches_only(record, &args.only))
        .map(|record| build_extension_report(record, &args.only))
        .collect();
    if args.verbose {
        eprintln!(
            "[ext-audit] discovered {} directories, {} manifests, {} unique ids; selected {} report(s)",
            scan.directories.len(),
            scan.directories
                .iter()
                .filter(|d| d.status != "missing-manifest" && d.status != "parse-error")
                .count(),
            total_unique,
            reports.len()
        );
    }

    let mut host_report = HostReport::default();
    host_report.workbench = !args.headless;
    let mut ready_extensions: Vec<ExtensionInfo> = Vec::new();
    let mut notifications: Vec<NotificationSummary> = Vec::new();
    let mut host_logs: Vec<String> = Vec::new();
    let mut workspace_display = args
        .workspace
        .as_ref()
        .map(|path| absolute_lexical(path).to_string_lossy().into_owned())
        .unwrap_or_else(|| "(temporary fixture workspace; not created in --list-only)".to_string());
    let workspace_is_temporary = args.workspace.is_none();
    let mut temp_root_opt: Option<PathBuf> = None;
    let mut _temp_guard: Option<TempDirGuard> = None;

    if args.list_only {
        host_report.workspace = workspace_display.clone();
        finalize_runtime_reports(&args, &mut host_report, &mut reports, &[]);
        if args.verbose {
            eprintln!("[ext-audit] --list-only: skipping host launch");
        }
    } else {
        let temp_base = PathBuf::from("/tmp/opencode");
        fs::create_dir_all(&temp_base).map_err(|err| {
            format!(
                "failed to create temporary base {}: {err}",
                temp_base.display()
            )
        })?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp_root = temp_base.join(format!("ext-audit-{}-{}", std::process::id(), nanos));
        fs::create_dir_all(&temp_root).map_err(|err| {
            format!(
                "failed to create temporary directory {}: {err}",
                temp_root.display()
            )
        })?;
        temp_root_opt = Some(temp_root.clone());
        _temp_guard = Some(TempDirGuard::new(temp_root.clone(), args.keep_temp));

        let (workspace_root, docs_root) = match &args.workspace {
            Some(path) => {
                let workspace = absolute_lexical(path);
                let metadata = fs::metadata(&workspace)
                    .map_err(|err| format!("workspace {}: {err}", workspace.display()))?;
                if !metadata.is_dir() {
                    return Err(format!(
                        "workspace is not a directory: {}",
                        workspace.display()
                    ));
                }
                workspace_display = workspace.to_string_lossy().into_owned();
                (workspace, temp_root.join("audit-docs"))
            }
            None => {
                let workspace = temp_root.join("workspace");
                workspace_display = workspace.to_string_lossy().into_owned();
                (workspace.clone(), workspace)
            }
        };

        let docs = prepare_docs(&docs_root, &reports)?;
        let workspace_entries = collect_workspace_entries(&workspace_root);
        compute_expected_triggers(&mut reports, &docs, &workspace_entries);
        let expected: HashSet<usize> = reports
            .iter()
            .enumerate()
            .filter(|(_, report)| report.expected_to_activate)
            .map(|(idx, _)| idx)
            .collect();
        if args.verbose {
            eprintln!(
                "[ext-audit] prepared {} fixture/trigger docs in {}, workspace entries {}, expected activations {}",
                docs.len(),
                docs_root.display(),
                workspace_entries.len(),
                expected.len()
            );
        }

        if reports.is_empty() {
            host_report.workspace = workspace_display.clone();
            host_report.temp_dir = Some(temp_root.to_string_lossy().into_owned());
            finalize_runtime_reports(&args, &mut host_report, &mut reports, &[]);
            if args.verbose {
                eprintln!("[ext-audit] no extensions selected; skipping host launch");
            }
        } else {
            let (host_ext_dirs, host_dirs): (Vec<PathBuf>, Vec<PathBuf>) = if args.only.is_empty() {
                (
                    extensions_dirs.clone(),
                    reports
                        .iter()
                        .map(|report| PathBuf::from(&report.dir))
                        .collect(),
                )
            } else {
                let stage_dir = temp_root.join("extensions");
                fs::create_dir_all(&stage_dir).map_err(|err| {
                    format!(
                        "failed to create staging directory {}: {err}",
                        stage_dir.display()
                    )
                })?;
                let mut used_names: HashSet<String> = HashSet::new();
                let mut staged_dirs: Vec<PathBuf> = Vec::new();
                for (idx, report) in reports.iter().enumerate() {
                    let mut name = report.folder_name.clone();
                    if used_names.contains(&name) {
                        name = format!("{}-audit{}", report.folder_name, idx + 1);
                    }
                    let mut suffix = idx + 2;
                    while used_names.contains(&name) {
                        name = format!("{}-audit{}", report.folder_name, suffix);
                        suffix += 1;
                    }
                    used_names.insert(name.clone());
                    let link = stage_dir.join(&name);
                    symlink_dir(Path::new(&report.dir), &link).map_err(|err| {
                        format!(
                            "failed to stage extension {} at {}: {err}",
                            report.id,
                            link.display()
                        )
                    })?;
                    staged_dirs.push(link);
                }
                (vec![stage_dir], staged_dirs)
            };

            if args.verbose {
                eprintln!(
                    "[ext-audit] starting extension host (workbench={}, staged={})",
                    !args.headless,
                    !args.only.is_empty()
                );
            }
            let output = run_host(
                &args,
                &workspace_root,
                &temp_root,
                &docs,
                &mut reports,
                host_ext_dirs,
                host_dirs,
                &expected,
            );
            host_report = output.host_report;
            let ready_commands = output.ready_commands;
            ready_extensions = output.ready_extensions;
            notifications = output.notifications;
            host_logs = output.host_logs;
            finalize_runtime_reports(&args, &mut host_report, &mut reports, &ready_commands);
            if args.verbose {
                eprintln!(
                    "[ext-audit] host finished: ready={} pid={:?} activated={} failed={} timedOut={} crashed={}",
                    yes_no(host_report.ready),
                    host_report.pid,
                    host_report.activated,
                    host_report.failed,
                    yes_no(host_report.timed_out),
                    yes_no(host_report.crashed)
                );
            }
        }
    }

    let (static_totals, host_totals) =
        compute_contribution_totals(&reports, &ready_extensions, host_report.ready);
    let summary = build_summary(
        &args,
        &scan,
        &reports,
        &host_report,
        &notifications,
        static_totals,
        host_totals,
    );
    let mode = ReportMode {
        workbench: !args.headless,
        list_only: args.list_only,
        headless: args.headless,
        timeout_seconds: args.timeout_secs,
        only: args.only.clone(),
        extensions_dirs: extensions_dirs
            .iter()
            .map(|dir| dir.to_string_lossy().into_owned())
            .collect(),
        workspace: workspace_display,
        workspace_is_temporary,
        out_json: args.out.to_string_lossy().into_owned(),
        out_markdown: args.markdown.to_string_lossy().into_owned(),
    };
    let temp_dir_kept = if args.keep_temp {
        temp_root_opt
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
    } else {
        None
    };
    let report = AuditReport {
        schema_version: 1,
        generated_at,
        generated_at_unix: now_secs,
        tool: format!("ext-audit {}", env!("CARGO_PKG_VERSION")),
        mode,
        summary,
        host: host_report,
        extensions: reports,
        missing_manifests: scan.missing_manifests,
        parse_errors: scan.parse_errors,
        scan_errors: scan.scan_errors,
        directories: scan.directories,
        notifications,
        host_logs,
        temp_dir_kept,
    };

    let json_text = serde_json::to_string_pretty(&report)
        .map_err(|err| format!("failed to serialize JSON report: {err}"))?;
    let markdown_text = render_markdown(&report);
    write_report_file(&args.out, &format!("{json_text}\n"))?;
    write_report_file(&args.markdown, &markdown_text)?;
    let concise = concise_summary(&report);
    if args.json {
        println!("{json_text}");
        eprint!("{concise}");
    } else {
        print!("{concise}");
    }
    if args.verbose {
        eprintln!(
            "[ext-audit] wrote JSON report {} and Markdown report {}",
            args.out.display(),
            args.markdown.display()
        );
    }
    drop(_temp_guard);
    Ok(())
}

fn main() {
    let args = parse_args();
    if let Err(err) = run(args) {
        eprintln!("ext-audit: {err}");
        std::process::exit(1);
    }
}
