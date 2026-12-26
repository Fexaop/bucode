//! Debugger model: `.vscode/launch.json` parsing, variable substitution,
//! breakpoints and the UI-facing debug session state. No UI imports.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::settings::parse_jsonc;

/// One entry from `.vscode/launch.json` `configurations`.
#[derive(Clone, Debug, PartialEq)]
pub struct LaunchConfig {
    pub name: String,
    /// Debugger type (`type` in launch.json), matched against configured
    /// debug adapters.
    pub kind: String,
    /// `launch` or `attach`.
    pub request: String,
    pub program: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub stop_on_entry: bool,
    /// Original JSON object, sent to the adapter with variables resolved.
    pub raw: Value,
}

/// A source breakpoint. Lines are 0-based internally (DAP uses 1-based).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Breakpoint {
    pub path: PathBuf,
    pub line: usize,
    pub verified: bool,
    pub condition: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugStatus {
    Inactive,
    Starting,
    Running,
    Stopped,
    Terminated,
}

impl DebugStatus {
    pub fn is_active(self) -> bool {
        !matches!(self, DebugStatus::Inactive | DebugStatus::Terminated)
    }
}

/// A stack frame returned by `stackTrace`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapFrame {
    pub id: i64,
    pub name: String,
    pub source_path: Option<PathBuf>,
    /// 0-based line.
    pub line: usize,
    /// 0-based column.
    pub column: usize,
}

/// A scope returned by `scopes`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapScope {
    pub name: String,
    pub variables_reference: i64,
    pub expensive: bool,
}

/// A variable returned by `variables`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DapVariable {
    pub name: String,
    pub value: String,
    pub type_name: Option<String>,
    pub variables_reference: i64,
}

/// Everything the workbench renders for the debugger.
#[derive(Clone, Debug)]
pub struct DebugState {
    pub status: DebugStatus,
    pub config_name: Option<String>,
    pub thread_id: Option<i64>,
    pub frames: Vec<DapFrame>,
    pub selected_frame: usize,
    pub scopes: Vec<DapScope>,
    pub variables: Vec<DapVariable>,
    /// Variables keyed by `DapScope::variables_reference`, in arrival order.
    pub variables_by_ref: BTreeMap<i64, Vec<DapVariable>>,
    /// Currently stopped source location (canonical-ish path, 0-based line).
    pub current_line: Option<(PathBuf, usize)>,
    pub stop_reason: Option<String>,
    pub breakpoints: Vec<Breakpoint>,
    /// Lines printed to the Debug Console.
    pub console: Vec<String>,
    /// Prompt contents in the Debug Console.
    pub console_input: String,
    /// Selected launch configuration index in the Run and Debug view.
    pub selected_config: usize,
    /// Whether the adapter advertised `supportsEvaluateForHovers`/evaluate.
    pub supports_evaluate: bool,
    /// Whether the adapter advertised `supportsTerminateRequest`.
    pub supports_terminate: bool,
    /// Whether the adapter advertised `supportsConfigurationDoneRequest`.
    pub supports_configuration_done: bool,
    /// Whether the adapter advertised `supportsRestartRequest`.
    pub supports_restart: bool,
}

impl Default for DebugState {
    fn default() -> Self {
        DebugState {
            status: DebugStatus::Inactive,
            config_name: None,
            thread_id: None,
            frames: Vec::new(),
            selected_frame: 0,
            scopes: Vec::new(),
            variables: Vec::new(),
            variables_by_ref: BTreeMap::new(),
            current_line: None,
            stop_reason: None,
            breakpoints: Vec::new(),
            console: Vec::new(),
            console_input: String::new(),
            selected_config: 0,
            supports_evaluate: true,
            supports_terminate: false,
            supports_configuration_done: true,
            supports_restart: false,
        }
    }
}

impl DebugState {
    pub fn is_active(&self) -> bool {
        self.status.is_active()
    }

    pub fn is_stopped(&self) -> bool {
        self.status == DebugStatus::Stopped
    }

    pub fn breakpoint_at(&self, path: &Path, line: usize) -> bool {
        let key = normalize_path(path);
        self.breakpoints
            .iter()
            .any(|b| b.line == line && normalize_path(&b.path) == key)
    }

    pub fn breakpoints_for(&self, path: &Path) -> Vec<&Breakpoint> {
        let key = normalize_path(path);
        self.breakpoints
            .iter()
            .filter(|b| normalize_path(&b.path) == key)
            .collect()
    }

    /// Toggle a breakpoint and return whether it is now set.
    pub fn toggle_breakpoint(&mut self, path: &Path, line: usize) -> bool {
        let key = normalize_path(path);
        if let Some(pos) = self
            .breakpoints
            .iter()
            .position(|b| b.line == line && normalize_path(&b.path) == key)
        {
            self.breakpoints.remove(pos);
            false
        } else {
            self.breakpoints.push(Breakpoint {
                path: path.to_path_buf(),
                line,
                verified: false,
                condition: None,
            });
            self.breakpoints.sort_by(|a, b| {
                normalize_path(&a.path)
                    .cmp(&normalize_path(&b.path))
                    .then(a.line.cmp(&b.line))
            });
            true
        }
    }

    pub fn remove_breakpoint(&mut self, path: &Path, line: usize) {
        let key = normalize_path(path);
        self.breakpoints
            .retain(|b| !(b.line == line && normalize_path(&b.path) == key));
    }

    pub fn push_console(&mut self, line: String) {
        self.console.push(line);
        if self.console.len() > 2000 {
            let drop = self.console.len() - 2000;
            self.console.drain(..drop);
        }
    }

    pub fn reset_session(&mut self) {
        self.status = DebugStatus::Inactive;
        self.config_name = None;
        self.thread_id = None;
        self.frames.clear();
        self.selected_frame = 0;
        self.scopes.clear();
        self.variables.clear();
        self.variables_by_ref.clear();
        self.current_line = None;
        self.stop_reason = None;
    }

    /// Clear per-stop stack/variable state (when resuming or before a new stop).
    pub fn clear_stopped_state(&mut self) {
        self.frames.clear();
        self.selected_frame = 0;
        self.scopes.clear();
        self.variables.clear();
        self.variables_by_ref.clear();
        self.current_line = None;
        self.stop_reason = None;
    }

    /// Recompute the flat `variables` list from the first scope in `scopes`.
    pub fn rebuild_variables(&mut self) {
        self.variables.clear();
        for scope in &self.scopes {
            if let Some(vars) = self.variables_by_ref.get(&scope.variables_reference) {
                self.variables = vars.clone();
                return;
            }
        }
    }
}

pub fn normalize_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Parse `.vscode/launch.json` (JSONC). Missing file yields an empty list.
pub fn load_launch_configs(root: &Path) -> Result<Vec<LaunchConfig>, String> {
    let path = root.join(".vscode").join("launch.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    parse_launch_json(&text)
}

/// Parse the contents of a launch.json file.
pub fn parse_launch_json(text: &str) -> Result<Vec<LaunchConfig>, String> {
    let value = parse_jsonc(text)?;
    let Some(items) = value.get("configurations").and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(kind) = obj.get("type").and_then(|v| v.as_str()) else {
            continue;
        };
        if kind.trim().is_empty() {
            continue;
        }
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(kind)
            .to_string();
        let request = obj
            .get("request")
            .and_then(|v| v.as_str())
            .unwrap_or("launch")
            .to_string();
        let program = obj
            .get("program")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let args = match obj.get("args") {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    Value::Bool(b) => Some(b.to_string()),
                    _ => None,
                })
                .collect(),
            Some(Value::String(s)) => s.split_whitespace().map(str::to_string).collect(),
            _ => Vec::new(),
        };
        let cwd = obj
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let mut env = BTreeMap::new();
        if let Some(map) = obj.get("env").and_then(|v| v.as_object()) {
            for (k, v) in map {
                let text = match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => continue,
                };
                env.insert(k.clone(), text);
            }
        }
        let stop_on_entry = obj
            .get("stopOnEntry")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        out.push(LaunchConfig {
            name,
            kind: kind.to_string(),
            request,
            program,
            args,
            cwd,
            env,
            stop_on_entry,
            raw: item.clone(),
        });
    }
    Ok(out)
}

/// Resolve VS Code-style variables in a launch configuration.
/// Supports `${workspaceFolder}`, `${workspaceFolderBasename}`, `${file}`,
/// `${fileBasename}`, `${fileBasenameNoExtension}`, `${fileDirname}`,
/// `${fileExtname}`, `${relativeFile}`, `${pathSeparator}` and
/// `${env:NAME}`.
pub fn resolve_config(config: &LaunchConfig, root: Option<&Path>, active_file: Option<&Path>) -> LaunchConfig {
    let mut resolved = config.clone();
    let resolve = |s: &str| resolve_string(s, root, active_file);
    resolved.name = resolve(&config.name);
    resolved.program = config.program.as_deref().map(resolve);
    resolved.args = config.args.iter().map(|a| resolve(a)).collect();
    resolved.cwd = config.cwd.as_deref().map(resolve);
    resolved.env = config
        .env
        .iter()
        .map(|(k, v)| (k.clone(), resolve(v)))
        .collect();
    resolved.raw = resolve_value(&config.raw, root, active_file);
    resolved
}

pub fn resolve_string(input: &str, root: Option<&Path>, active_file: Option<&Path>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after[..end];
        let replacement = match name {
            "workspaceFolder" => root.map(|p| p.display().to_string()),
            "workspaceFolderBasename" => root
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned()),
            "file" => active_file.map(|p| p.display().to_string()),
            "relativeFile" => active_file.and_then(|p| {
                root.and_then(|r| p.strip_prefix(r).ok())
                    .map(|p| p.display().to_string())
                    .or_else(|| Some(p.display().to_string()))
            }),
            "fileBasename" => active_file
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned()),
            "fileBasenameNoExtension" => active_file
                .and_then(|p| p.file_stem())
                .map(|n| n.to_string_lossy().into_owned()),
            "fileDirname" => active_file
                .and_then(|p| p.parent())
                .map(|p| p.display().to_string()),
            "fileExtname" => active_file
                .and_then(|p| p.extension())
                .map(|e| format!(".{}", e.to_string_lossy())),
            "pathSeparator" => Some(std::path::MAIN_SEPARATOR.to_string()),
            other if other.starts_with("env:") => {
                std::env::var(&other[4..]).ok()
            }
            _ => None,
        };
        match replacement {
            Some(value) => out.push_str(&value),
            None => {
                out.push_str("${");
                out.push_str(name);
                out.push('}');
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn resolve_value(value: &Value, root: Option<&Path>, active_file: Option<&Path>) -> Value {
    match value {
        Value::String(s) => Value::String(resolve_string(s, root, active_file)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| resolve_value(v, root, active_file))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), resolve_value(v, root, active_file)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_launch_json_with_comments_and_variables() {
        let configs = parse_launch_json(
            r#"{
                // debug configs
                "version": "0.2.0",
                "configurations": [
                    {
                        "name": "Debug Rust",
                        "type": "lldb",
                        "request": "launch",
                        "program": "${workspaceFolder}/target/debug/app",
                        "args": ["--flag", "${fileBasename}"],
                        "cwd": "${workspaceFolder}",
                        "env": { "RUST_LOG": "debug", "HOME": "${env:HOME}" },
                        "stopOnEntry": true,
                    },
                    { "type": "python", "request": "attach", "program": "app.py" },
                    { "name": "missing type" },
                ],
            }"#,
        )
        .unwrap();
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].name, "Debug Rust");
        assert_eq!(configs[0].kind, "lldb");
        assert_eq!(configs[0].args, vec!["--flag", "${fileBasename}"]);
        assert!(configs[0].stop_on_entry);
        assert_eq!(configs[1].name, "python");
        assert_eq!(configs[1].request, "attach");

        let root = Path::new("/work/proj");
        let file = Path::new("/work/proj/src/main.rs");
        let resolved = resolve_config(&configs[0], Some(root), Some(file));
        assert_eq!(resolved.program.as_deref(), Some("/work/proj/target/debug/app"));
        assert_eq!(resolved.args, vec!["--flag", "main.rs"]);
        assert_eq!(resolved.cwd.as_deref(), Some("/work/proj"));
        assert_eq!(resolved.env["RUST_LOG"], "debug");
        assert_eq!(resolved.raw["program"], "/work/proj/target/debug/app");
        assert_eq!(
            resolve_string("${relativeFile}:${fileExtname}:${fileDirname}", Some(root), Some(file)),
            "src/main.rs:.rs:/work/proj/src"
        );
    }

    #[test]
    fn toggles_and_removes_breakpoints() {
        let mut state = DebugState::default();
        let path = PathBuf::from("/tmp/a.rs");
        assert!(state.toggle_breakpoint(&path, 3));
        assert!(state.toggle_breakpoint(&path, 1));
        assert!(state.breakpoint_at(&path, 3));
        assert_eq!(state.breakpoints.len(), 2);
        assert_eq!(state.breakpoints[0].line, 1);
        assert!(!state.toggle_breakpoint(&path, 3));
        assert!(!state.breakpoint_at(&path, 3));
        state.remove_breakpoint(&path, 1);
        assert!(state.breakpoints.is_empty());
    }
}
