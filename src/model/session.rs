//! Session restore: open tabs, untitled buffer contents, dirty-file backups,
//! cursors, selections and scroll offsets, stored per workspace under
//! `<config>/User/sessions/` (backups under `<config>/User/backups/`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SessionFile {
    /// Workspace-relative or absolute path of a saved file.
    #[serde(default)]
    pub path: Option<String>,
    /// Name for an untitled buffer (`Untitled-1`).
    #[serde(default)]
    pub untitled: Option<String>,
    /// Text of an untitled buffer, so unsaved work survives a restart.
    #[serde(default)]
    pub text: Option<String>,
    /// Whether the buffer had unsaved changes when the session was saved.
    #[serde(default)]
    pub dirty: bool,
    /// Backup file name under the workspace backup directory for a dirty
    /// saved file. Untitled buffers keep their text inline above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
    #[serde(default)]
    pub cursor_line: usize,
    #[serde(default)]
    pub cursor_col: usize,
    #[serde(default)]
    pub anchor_line: usize,
    #[serde(default)]
    pub anchor_col: usize,
    #[serde(default)]
    pub scroll_x: f32,
    #[serde(default)]
    pub scroll_y: f32,
    /// Stored start lines of explicitly folded ranges.
    #[serde(default)]
    pub folds: Vec<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct PersistedSourceBreakpoint {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub line: usize,
    /// Zero-based column for inline breakpoints; absent for line breakpoints.
    #[serde(default)]
    pub column: Option<usize>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub condition: Option<String>,
    #[serde(default)]
    pub hit_condition: Option<String>,
    #[serde(default)]
    pub log_message: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedFunctionBreakpoint {
    pub name: String,
    #[serde(default)]
    pub condition: Option<String>,
    #[serde(default)]
    pub hit_condition: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedDataBreakpoint {
    pub data_id: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub access_type: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedExceptionFilter {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub selected: bool,
    #[serde(default)]
    pub supports_condition: bool,
    #[serde(default)]
    pub condition_description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SessionState {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub files: Vec<SessionFile>,
    #[serde(default)]
    pub active: Option<usize>,
    #[serde(default)]
    pub sidebar: Option<String>,
    #[serde(default = "default_true")]
    pub sidebar_visible: bool,
    #[serde(default)]
    pub panel: Option<String>,
    #[serde(default)]
    pub panel_visible: bool,
    #[serde(default)]
    pub debug_source_breakpoints: Vec<PersistedSourceBreakpoint>,
    #[serde(default)]
    pub debug_function_breakpoints: Vec<PersistedFunctionBreakpoint>,
    #[serde(default)]
    pub debug_data_breakpoints: Vec<PersistedDataBreakpoint>,
    #[serde(default)]
    pub debug_exception_filters: Vec<PersistedExceptionFilter>,
    /// Editor find query/replacement history, oldest first.
    #[serde(default)]
    pub find_history: Vec<String>,
    #[serde(default)]
    pub replace_history: Vec<String>,
    /// Workspace search query/replacement history, oldest first.
    #[serde(default)]
    pub search_history: Vec<String>,
    #[serde(default)]
    pub search_replace_history: Vec<String>,
    /// Last workspace search inputs and toggles.
    #[serde(default)]
    pub search_query: String,
    #[serde(default)]
    pub search_replace: String,
    #[serde(default)]
    pub search_include: String,
    #[serde(default)]
    pub search_exclude: String,
    #[serde(default)]
    pub search_case_sensitive: bool,
    #[serde(default)]
    pub search_whole_word: bool,
    #[serde(default)]
    pub search_regex: bool,
    #[serde(default)]
    pub search_preserve_case: bool,
    #[serde(default)]
    pub search_replace_open: bool,
}

fn default_version() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

impl Default for SessionState {
    fn default() -> Self {
        SessionState {
            version: 1,
            files: Vec::new(),
            active: None,
            sidebar: None,
            sidebar_visible: true,
            panel: None,
            panel_visible: false,
            debug_source_breakpoints: Vec::new(),
            debug_function_breakpoints: Vec::new(),
            debug_data_breakpoints: Vec::new(),
            debug_exception_filters: Vec::new(),
            find_history: Vec::new(),
            replace_history: Vec::new(),
            search_history: Vec::new(),
            search_replace_history: Vec::new(),
            search_query: String::new(),
            search_replace: String::new(),
            search_include: String::new(),
            search_exclude: String::new(),
            search_case_sensitive: false,
            search_whole_word: false,
            search_regex: false,
            search_preserve_case: false,
            search_replace_open: false,
        }
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn workspace_key(root: Option<&Path>) -> String {
    match root {
        Some(root) => format!("{:016x}", fnv1a(root.to_string_lossy().as_bytes())),
        None => "no-workspace".to_string(),
    }
}

/// Session file for a workspace root (or `no-workspace` when there is none).
pub fn session_path(config: &Path, root: Option<&Path>) -> PathBuf {
    let key = workspace_key(root);
    config
        .join("User")
        .join("sessions")
        .join(format!("{key}.json"))
}

/// Directory holding hot-exit backup files for a workspace.
pub fn session_backup_dir(config: &Path, root: Option<&Path>) -> PathBuf {
    config
        .join("User")
        .join("backups")
        .join(workspace_key(root))
}

/// Deterministic backup file name for a saved file path.
pub fn session_backup_name(path: &Path) -> String {
    format!("file-{:016x}.bak", fnv1a(path.to_string_lossy().as_bytes()))
}

/// Whether a session-supplied backup name is a single safe path segment.
pub fn is_safe_backup_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Resolve a validated backup file name inside the workspace backup dir.
pub fn session_backup_path(config: &Path, root: Option<&Path>, name: &str) -> Option<PathBuf> {
    if !is_safe_backup_name(name) {
        return None;
    }
    Some(session_backup_dir(config, root).join(name))
}

pub fn load_session(config: &Path, root: Option<&Path>) -> Option<SessionState> {
    let path = session_path(config, root);
    let text = super::read_text_file_limited(&path, super::MAX_WORKSPACE_TEXT_BYTES).ok()?;
    serde_json::from_str::<SessionState>(&text).ok()
}

pub fn encode_session(state: &SessionState) -> Option<String> {
    serde_json::to_string(state).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_round_trip_and_paths() {
        let dir = std::env::temp_dir().join(format!("bucode-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let state = SessionState {
            version: 1,
            files: vec![SessionFile {
                path: Some("src/main.rs".into()),
                untitled: None,
                text: None,
                dirty: true,
                backup: Some(session_backup_name(Path::new("src/main.rs"))),
                cursor_line: 3,
                cursor_col: 7,
                anchor_line: 1,
                anchor_col: 0,
                scroll_x: 0.0,
                scroll_y: 57.0,
                folds: vec![2, 9],
            }],
            active: Some(0),
            sidebar: Some("Explorer".into()),
            sidebar_visible: false,
            panel: Some("Terminal".into()),
            panel_visible: true,
            debug_source_breakpoints: vec![PersistedSourceBreakpoint {
                path: "src/main.rs".into(),
                line: 2,
                column: Some(4),
                enabled: true,
                condition: Some("x > 0".into()),
                hit_condition: Some("2".into()),
                log_message: Some("x={x}".into()),
            }],
            debug_function_breakpoints: vec![PersistedFunctionBreakpoint {
                name: "compute".into(),
                condition: Some("x > 1".into()),
                hit_condition: None,
                enabled: false,
            }],
            debug_data_breakpoints: vec![PersistedDataBreakpoint {
                data_id: "data:x".into(),
                description: "Change of x".into(),
                access_type: Some("write".into()),
                enabled: true,
            }],
            debug_exception_filters: vec![PersistedExceptionFilter {
                id: "uncaught".into(),
                label: "Uncaught Exceptions".into(),
                default: true,
                selected: false,
                supports_condition: true,
                condition_description: Some("cond".into()),
            }],
            find_history: vec!["alpha".into(), "beta".into()],
            replace_history: vec!["one".into()],
            search_history: vec!["needle".into()],
            search_replace_history: vec!["pin".into()],
            search_query: "needle".into(),
            search_replace: "pin".into(),
            search_include: "src/**".into(),
            search_exclude: "*.min.js".into(),
            search_case_sensitive: true,
            search_whole_word: true,
            search_regex: true,
            search_preserve_case: true,
            search_replace_open: true,
        };
        let path = session_path(&dir, Some(&root));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, encode_session(&state).unwrap()).unwrap();
        let loaded = load_session(&dir, Some(&root)).unwrap();
        assert_eq!(loaded, state);
        // Different roots get different files.
        assert_ne!(session_path(&dir, Some(&root)), session_path(&dir, Some(&dir)));
        assert_ne!(session_path(&dir, None), session_path(&dir, Some(&root)));
        assert!(is_safe_backup_name("file-0123.bak"));
        assert!(!is_safe_backup_name("../escape"));
        assert!(!is_safe_backup_name("nested/file"));
        assert!(!is_safe_backup_name(""));
        assert!(session_backup_path(&dir, Some(&root), "../escape").is_none());
        assert_eq!(
            session_backup_path(&dir, Some(&root), "file-0123.bak").unwrap(),
            session_backup_dir(&dir, Some(&root)).join("file-0123.bak")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
