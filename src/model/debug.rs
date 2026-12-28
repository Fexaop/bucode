//! Debugger model: breakpoints, VS Code `launch.json` configurations and the
//! plain data behind the Run and Debug view. No UI or process handling lives
//! here; `services::dap` speaks Debug Adapter Protocol and
//! `workbench::debug` owns the UI state machine.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::settings::parse_jsonc;

/// Resolve symlinks / relative segments so breakpoints and stack-frame paths
/// compare reliably. Falls back to the original path when it does not exist.
pub fn normalize_debug_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Breakpoint {
    pub path: PathBuf,
    /// Zero-based line number.
    pub line: usize,
    /// Zero-based character column for an inline breakpoint; `None` for a
    /// line breakpoint.
    pub column: Option<usize>,
    pub enabled: bool,
    pub verified: bool,
    /// Expression evaluated at the stop; the breakpoint is ignored when falsy.
    pub condition: Option<String>,
    /// Hit count specification (`3`, `>= 3`, `% 2`, ...).
    pub hit_condition: Option<String>,
    /// Logpoint template with `{expression}` placeholders; matching stops log
    /// the expanded message and continue without pausing.
    pub log_message: Option<String>,
    /// Adapter-assigned DAP breakpoint id from the `setBreakpoints` response.
    pub dap_id: Option<i64>,
    /// Number of times this breakpoint location has been hit in the session.
    pub hits: u64,
}

impl Breakpoint {
    pub fn is_inline(&self) -> bool {
        self.column.is_some()
    }

    /// Human-readable location such as `line 4` or `line 4:6`.
    pub fn location_label(&self) -> String {
        match self.column {
            Some(column) => format!("line {}:{}", self.line + 1, column + 1),
            None => format!("line {}", self.line + 1),
        }
    }
}

fn breakpoint_index(list: &[Breakpoint], line: usize, column: Option<usize>) -> Option<usize> {
    list.iter()
        .position(|breakpoint| breakpoint.line == line && breakpoint.column == column)
}

/// Reset verification for source breakpoints matched by a response and drop
/// stale verification state for every breakpoint omitted from it.
fn clear_omitted_verification(list: &mut [Breakpoint], present: impl Fn(&Breakpoint) -> bool) {
    for breakpoint in list {
        breakpoint.verified = false;
        if !present(breakpoint) {
            breakpoint.dap_id = None;
        }
    }
}

/// All user breakpoints, grouped by canonicalized file path and sorted by
/// `(line, column)` (line breakpoints sort before inline breakpoints). Survives
/// debug sessions and workspace reloads.
#[derive(Clone, Debug, Default)]
pub struct BreakpointStore {
    by_path: BTreeMap<PathBuf, Vec<Breakpoint>>,
}

impl BreakpointStore {
    /// Add a breakpoint at `(line, column)` unless one already exists there.
    /// Returns true when a new breakpoint was added.
    pub fn add_at(&mut self, path: &Path, line: usize, column: Option<usize>) -> bool {
        let path = normalize_debug_path(path);
        let list = self.by_path.entry(path.clone()).or_default();
        if breakpoint_index(list, line, column).is_some() {
            return false;
        }
        list.push(Breakpoint {
            path,
            line,
            column,
            enabled: true,
            verified: false,
            condition: None,
            hit_condition: None,
            log_message: None,
            dap_id: None,
            hits: 0,
        });
        list.sort_by_key(|breakpoint| (breakpoint.line, breakpoint.column));
        true
    }

    pub fn add(&mut self, path: &Path, line: usize) -> bool {
        self.add_at(path, line, None)
    }

    /// Add a breakpoint at `(line, column)`, or remove it when already
    /// present. Returns true when a breakpoint was added.
    pub fn toggle_at(&mut self, path: &Path, line: usize, column: Option<usize>) -> bool {
        let path = normalize_debug_path(path);
        let mut added = true;
        let now_empty;
        {
            let list = self.by_path.entry(path.clone()).or_default();
            if let Some(i) = breakpoint_index(list, line, column) {
                list.remove(i);
                added = false;
            } else {
                list.push(Breakpoint {
                    path: path.clone(),
                    line,
                    column,
                    enabled: true,
                    verified: false,
                    condition: None,
                    hit_condition: None,
                    log_message: None,
                    dap_id: None,
                    hits: 0,
                });
                list.sort_by_key(|breakpoint| (breakpoint.line, breakpoint.column));
            }
            now_empty = list.is_empty();
        }
        if now_empty {
            self.by_path.remove(&path);
        }
        added
    }

    /// Add or remove a line breakpoint (`column == None`).
    pub fn toggle(&mut self, path: &Path, line: usize) -> bool {
        self.toggle_at(path, line, None)
    }

    /// Add or remove an inline breakpoint at a zero-based column.
    pub fn toggle_inline(&mut self, path: &Path, line: usize, column: usize) -> bool {
        self.toggle_at(path, line, Some(column))
    }

    pub fn set_enabled_at(
        &mut self,
        path: &Path,
        line: usize,
        column: Option<usize>,
        enabled: bool,
    ) -> bool {
        let path = normalize_debug_path(path);
        let Some(list) = self.by_path.get_mut(&path) else {
            return false;
        };
        let Some(index) = breakpoint_index(list, line, column) else {
            return false;
        };
        let bp = &mut list[index];
        if bp.enabled != enabled {
            bp.enabled = enabled;
            bp.verified = false;
            bp.dap_id = None;
        }
        true
    }

    pub fn set_enabled(&mut self, path: &Path, line: usize, enabled: bool) -> bool {
        self.set_enabled_at(path, line, None, enabled)
    }

    pub fn remove_at(&mut self, path: &Path, line: usize, column: Option<usize>) -> bool {
        let path = normalize_debug_path(path);
        let mut removed = false;
        let mut now_empty = false;
        if let Some(list) = self.by_path.get_mut(&path) {
            if let Some(i) = breakpoint_index(list, line, column) {
                list.remove(i);
                removed = true;
            }
            now_empty = list.is_empty();
        }
        if now_empty {
            self.by_path.remove(&path);
        }
        removed
    }

    pub fn remove(&mut self, path: &Path, line: usize) -> bool {
        self.remove_at(path, line, None)
    }

    pub fn clear(&mut self) {
        self.by_path.clear();
    }

    /// Mark breakpoints from a `setBreakpoints` response by exact position.
    /// Any breakpoint omitted from `updates` loses its previous verification
    /// state and adapter id, since it was not part of the latest response.
    pub fn apply_verified_entries(
        &mut self,
        path: &Path,
        updates: &[(usize, Option<usize>, bool)],
    ) {
        let path = normalize_debug_path(path);
        let Some(list) = self.by_path.get_mut(&path) else {
            return;
        };
        clear_omitted_verification(list, |breakpoint| {
            updates
                .iter()
                .any(|&(line, column, _)| breakpoint.line == line && breakpoint.column == column)
        });
        for &(line, column, verified) in updates {
            if let Some(index) = breakpoint_index(list, line, column) {
                list[index].verified = verified;
                if !verified {
                    list[index].dap_id = None;
                }
            }
        }
    }

    /// Mark line breakpoints from a `setBreakpoints` response. `lines` are
    /// zero-based lines in response order.
    pub fn apply_verified(&mut self, path: &Path, updates: &[(usize, bool)]) {
        let path = normalize_debug_path(path);
        let Some(list) = self.by_path.get_mut(&path) else {
            return;
        };
        clear_omitted_verification(list, |breakpoint| {
            breakpoint.column.is_none() && updates.iter().any(|&(line, _)| breakpoint.line == line)
        });
        for &(line, verified) in updates {
            if let Some(index) = breakpoint_index(list, line, None) {
                list[index].verified = verified;
                if !verified {
                    list[index].dap_id = None;
                }
            }
        }
    }

    /// Update condition / hit-condition / logpoint metadata for a breakpoint.
    pub fn set_metadata_at(
        &mut self,
        path: &Path,
        line: usize,
        column: Option<usize>,
        condition: Option<String>,
        hit_condition: Option<String>,
        log_message: Option<String>,
    ) -> bool {
        let path = normalize_debug_path(path);
        let Some(list) = self.by_path.get_mut(&path) else {
            return false;
        };
        let Some(index) = breakpoint_index(list, line, column) else {
            return false;
        };
        let clean = |value: Option<String>| -> Option<String> {
            value
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let condition = clean(condition);
        let hit_condition = clean(hit_condition);
        let log_message = clean(log_message);
        let bp = &mut list[index];
        let changed = bp.condition != condition
            || bp.hit_condition != hit_condition
            || bp.log_message != log_message;
        bp.condition = condition;
        bp.hit_condition = hit_condition;
        bp.log_message = log_message;
        if changed {
            bp.verified = false;
            bp.dap_id = None;
        }
        true
    }

    pub fn set_metadata(
        &mut self,
        path: &Path,
        line: usize,
        condition: Option<String>,
        hit_condition: Option<String>,
        log_message: Option<String>,
    ) -> bool {
        self.set_metadata_at(path, line, None, condition, hit_condition, log_message)
    }

    pub fn set_dap_id_at(
        &mut self,
        path: &Path,
        line: usize,
        column: Option<usize>,
        id: i64,
    ) -> bool {
        let path = normalize_debug_path(path);
        let Some(list) = self.by_path.get_mut(&path) else {
            return false;
        };
        let Some(index) = breakpoint_index(list, line, column) else {
            return false;
        };
        list[index].dap_id = Some(id);
        true
    }

    pub fn set_dap_id(&mut self, path: &Path, line: usize, id: i64) -> bool {
        self.set_dap_id_at(path, line, None, id)
    }

    pub fn by_dap_id(&self, id: i64) -> Option<Breakpoint> {
        self.by_path
            .values()
            .flat_map(|list| list.iter())
            .find(|bp| bp.dap_id == Some(id))
            .cloned()
    }

    /// Return the breakpoint at an exact position, falling back to the line
    /// breakpoint (and then any breakpoint on that line).
    pub fn at_position(
        &self,
        path: &Path,
        line: usize,
        column: Option<usize>,
    ) -> Option<Breakpoint> {
        let path = normalize_debug_path(path);
        let list = self.by_path.get(&path)?;
        list.iter()
            .find(|bp| bp.line == line && bp.column == column)
            .or_else(|| {
                list.iter()
                    .find(|bp| bp.line == line && bp.column.is_none())
            })
            .or_else(|| list.iter().find(|bp| bp.line == line))
            .cloned()
    }

    pub fn at_line(&self, path: &Path, line: usize) -> Option<Breakpoint> {
        self.at_position(path, line, None)
    }

    pub fn record_hit_at(&mut self, path: &Path, line: usize, column: Option<usize>) -> u64 {
        let path = normalize_debug_path(path);
        let Some(list) = self.by_path.get_mut(&path) else {
            return 0;
        };
        let Some(index) = breakpoint_index(list, line, column) else {
            return 0;
        };
        let bp = &mut list[index];
        bp.hits = bp.hits.saturating_add(1);
        bp.hits
    }

    pub fn record_hit(&mut self, path: &Path, line: usize) -> u64 {
        self.record_hit_at(path, line, None)
    }

    pub fn reset_hits(&mut self) {
        for list in self.by_path.values_mut() {
            for bp in list {
                bp.hits = 0;
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.by_path.values().all(Vec::is_empty)
    }

    pub fn len(&self) -> usize {
        self.by_path.values().map(Vec::len).sum()
    }

    /// `Some(enabled)` when a breakpoint exists at the exact position.
    pub fn state_for_at(&self, path: &Path, line: usize, column: Option<usize>) -> Option<bool> {
        let path = normalize_debug_path(path);
        let list = self.by_path.get(&path)?;
        let index = breakpoint_index(list, line, column)?;
        Some(list[index].enabled)
    }

    pub fn state_for(&self, path: &Path, line: usize) -> Option<bool> {
        self.state_for_at(path, line, None)
    }

    pub fn for_path(&self, path: &Path) -> Vec<Breakpoint> {
        self.by_path
            .get(path)
            .or_else(|| {
                let normalized = normalize_debug_path(path);
                self.by_path.get(&normalized)
            })
            .cloned()
            .unwrap_or_default()
    }

    /// Enabled breakpoints in request/display order.
    pub fn enabled_breakpoints(&self, path: &Path) -> Vec<Breakpoint> {
        let path = normalize_debug_path(path);
        self.by_path
            .get(&path)
            .map(|list| list.iter().filter(|bp| bp.enabled).cloned().collect())
            .unwrap_or_default()
    }

    pub fn enabled_lines(&self, path: &Path) -> Vec<usize> {
        let path = normalize_debug_path(path);
        self.by_path
            .get(&path)
            .map(|list| list.iter().filter(|b| b.enabled).map(|b| b.line).collect())
            .unwrap_or_default()
    }

    pub fn paths(&self) -> Vec<PathBuf> {
        self.by_path
            .iter()
            .filter(|(_, list)| !list.is_empty())
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Every breakpoint in stable file/line/column order.
    pub fn all(&self) -> Vec<Breakpoint> {
        self.by_path
            .values()
            .flat_map(|list| list.iter().cloned())
            .collect()
    }
}

// ==========================================================================
// launch.json

#[derive(Clone, Debug, PartialEq)]
pub struct LaunchConfig {
    pub name: String,
    pub request: String,
    pub debug_type: String,
    /// Raw configuration with variables not yet resolved (`${file}` etc. are
    /// resolved when a session starts, because the active editor can change).
    pub raw: Value,
}

pub fn launch_json_path(root: &Path) -> PathBuf {
    root.join(".vscode").join("launch.json")
}

/// Parse the `configurations` array of a launch.json document (JSONC).
pub fn parse_launch_configs(text: &str) -> Result<Vec<LaunchConfig>, String> {
    let value = parse_jsonc(text).map_err(|e| format!("launch.json: {e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "launch.json: top-level value must be an object".to_string())?;
    let list = obj
        .get("configurations")
        .and_then(Value::as_array)
        .ok_or_else(|| "launch.json: missing a \"configurations\" array".to_string())?;
    let mut configs = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let Some(map) = item.as_object() else {
            return Err(format!(
                "launch.json: configuration {} is not an object",
                i + 1
            ));
        };
        let name = map
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("launch.json: configuration {} has no name", i + 1))?;
        let debug_type = map
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("launch.json: configuration \"{name}\" has no debugger type"))?;
        let request = map
            .get("request")
            .and_then(Value::as_str)
            .unwrap_or("launch");
        configs.push(LaunchConfig {
            name: name.to_string(),
            request: request.to_string(),
            debug_type: debug_type.to_string(),
            raw: Value::Object(map.clone()),
        });
    }
    Ok(configs)
}

/// Load `<root>/.vscode/launch.json`. A missing file is an empty list, not an
/// error, so the Run and Debug view can offer to create one.
pub fn load_launch_configs(root: &Path) -> Result<Vec<LaunchConfig>, String> {
    let path = launch_json_path(root);
    match super::read_text_file_limited(&path, super::MAX_WORKSPACE_TEXT_BYTES) {
        Ok(text) => parse_launch_configs(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

struct VariableContext<'a> {
    workspace: Option<&'a Path>,
    file: Option<&'a Path>,
}

fn variable_value(name: &str, ctx: &VariableContext<'_>) -> Option<String> {
    let path_str = |p: &Path| p.to_string_lossy().into_owned();
    match name {
        "workspaceFolder" => ctx.workspace.map(path_str),
        "workspaceFolderBasename" => ctx
            .workspace
            .and_then(Path::file_name)
            .map(|s| s.to_string_lossy().into_owned()),
        "file" => ctx.file.map(path_str),
        "relativeFile" => ctx.file.map(|file| {
            ctx.workspace
                .and_then(|ws| file.strip_prefix(ws).ok())
                .unwrap_or(file)
                .to_string_lossy()
                .into_owned()
        }),
        "fileBasename" => ctx
            .file
            .and_then(Path::file_name)
            .map(|s| s.to_string_lossy().into_owned()),
        "fileBasenameNoExtension" => ctx
            .file
            .and_then(Path::file_stem)
            .map(|s| s.to_string_lossy().into_owned()),
        "fileDirname" => ctx.file.and_then(Path::parent).map(path_str),
        "fileExtname" => ctx
            .file
            .and_then(Path::extension)
            .map(|s| format!(".{}", s.to_string_lossy())),
        "pathSeparator" => Some(std::path::MAIN_SEPARATOR.to_string()),
        "userHome" => std::env::var("HOME").ok(),
        other => other
            .strip_prefix("env:")
            .and_then(|key| std::env::var(key).ok()),
    }
}

fn resolve_string(input: &str, ctx: &VariableContext<'_>) -> String {
    if !input.contains("${") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let name = &after[..end];
        if let Some(value) = variable_value(name, ctx) {
            out.push_str(&value);
        } else {
            out.push_str(&rest[start..start + 2 + end + 1]);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn resolve_value(value: &Value, ctx: &VariableContext<'_>) -> Value {
    match value {
        Value::String(s) => Value::String(resolve_string(s, ctx)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| resolve_value(item, ctx)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), resolve_value(v, ctx)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Resolve VS Code's launch variables (`${workspaceFolder}`, `${file}`,
/// `${fileBasename}`, `${fileDirname}`, `${relativeFile}`, `${env:NAME}` ...)
/// throughout a configuration. Unknown variables stay literal.
pub fn resolve_launch_config(
    config: &LaunchConfig,
    workspace: Option<&Path>,
    file: Option<&Path>,
) -> LaunchConfig {
    let ctx = VariableContext { workspace, file };
    let raw = resolve_value(&config.raw, &ctx);
    let str_field = |key: &str, fallback: &str| {
        raw.get(key)
            .and_then(Value::as_str)
            .unwrap_or(fallback)
            .to_string()
    };
    LaunchConfig {
        name: str_field("name", &config.name),
        request: str_field("request", &config.request),
        debug_type: str_field("type", &config.debug_type),
        raw,
    }
}

/// Parse `debugAdapterCommand` from a resolved configuration.
pub fn adapter_command_from_raw(raw: &Value) -> Option<Vec<String>> {
    let value = raw.get("debugAdapterCommand")?;
    let command: Vec<String> = match value {
        Value::String(s) if !s.trim().is_empty() => vec![s.trim().to_string()],
        Value::Array(items) => items
            .iter()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    };
    if command.is_empty() {
        None
    } else {
        Some(command)
    }
}

/// Arguments sent with DAP `launch`/`attach`: the resolved configuration
/// without bucode-only keys.
pub fn launch_request_arguments(raw: &Value) -> Value {
    let mut value = raw.clone();
    if let Some(obj) = value.as_object_mut() {
        obj.remove("debugAdapterCommand");
    }
    value
}

/// Environment variables requested by a launch configuration.
pub fn adapter_env(raw: &Value) -> Vec<(String, String)> {
    raw.get("env")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| match v {
                    Value::String(s) => Some((k.clone(), s.clone())),
                    Value::Number(n) => Some((k.clone(), n.to_string())),
                    Value::Bool(b) => Some((k.clone(), b.to_string())),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn config_cwd(raw: &Value) -> Option<PathBuf> {
    raw.get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

// ==========================================================================
// DAP payload parsing

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugThread {
    pub id: i64,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackFrame {
    pub id: i64,
    pub name: String,
    pub source: Option<PathBuf>,
    /// Zero-based line in the source.
    pub line: usize,
    pub column: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DebugVariable {
    pub name: String,
    pub value: String,
    pub type_name: Option<String>,
    pub variables_reference: i64,
    pub evaluate_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugScope {
    pub name: String,
    pub variables_reference: i64,
    pub expensive: bool,
    pub variables: Vec<DebugVariable>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchEntry {
    pub expression: String,
    pub value: Option<String>,
    pub error: bool,
    pub variables_reference: i64,
    pub indexed_variables: Option<usize>,
    pub named_variables: Option<usize>,
}

pub fn parse_threads(body: &Value) -> Vec<DebugThread> {
    body.get("threads")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = item.get("id").and_then(Value::as_i64)?;
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("Thread")
                        .to_string();
                    Some(DebugThread { id, name })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_stack_frames(body: &Value) -> Vec<StackFrame> {
    body.get("stackFrames")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = item.get("id").and_then(Value::as_i64)?;
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("frame")
                        .to_string();
                    let source = item
                        .get("source")
                        .and_then(|s| s.get("path"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|s| normalize_debug_path(Path::new(s)));
                    let line = item
                        .get("line")
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .saturating_sub(1) as usize;
                    let column = item
                        .get("column")
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .saturating_sub(1) as usize;
                    Some(StackFrame {
                        id,
                        name,
                        source,
                        line,
                        column,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_scopes(body: &Value) -> Vec<DebugScope> {
    body.get("scopes")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = item.get("name").and_then(Value::as_str)?.to_string();
                    let variables_reference = item
                        .get("variablesReference")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let expensive = item
                        .get("expensive")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    Some(DebugScope {
                        name,
                        variables_reference,
                        expensive,
                        variables: Vec::new(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_variables(body: &Value) -> Vec<DebugVariable> {
    body.get("variables")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = item.get("name").and_then(Value::as_str)?.to_string();
                    let value = item
                        .get("value")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let type_name = item
                        .get("type")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let variables_reference = item
                        .get("variablesReference")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let evaluate_name = item
                        .get("evaluateName")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    Some(DebugVariable {
                        name,
                        value,
                        type_name,
                        variables_reference,
                        evaluate_name,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Extract the display value from an `evaluate` response body.
pub fn parse_evaluate_result(body: &Value) -> String {
    if let Some(result) = body.get("result").and_then(Value::as_str) {
        if !result.is_empty() {
            return result.to_string();
        }
    }
    if let Some(value) = body.get("value").and_then(Value::as_str) {
        if !value.is_empty() {
            return value.to_string();
        }
    }
    if let Some(result) = body.get("result") {
        if !result.is_null() {
            return result.to_string();
        }
    }
    String::new()
}

/// Remove ANSI SGR/CSI/OSC escape sequences from adapter output.
pub fn strip_ansi(input: &str) -> String {
    if !input.contains('\u{1b}') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(_) | None => {}
        }
    }
    out
}

// ==========================================================================
// Workbench view state

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugPhase {
    Idle,
    Starting,
    Running,
    Stopped,
    Terminated,
}

impl DebugPhase {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            DebugPhase::Starting | DebugPhase::Running | DebugPhase::Stopped
        )
    }
}

#[derive(Clone, Debug)]
pub struct DebugState {
    pub phase: DebugPhase,
    pub breakpoints: BreakpointStore,
    pub configs: Vec<LaunchConfig>,
    pub configs_error: Option<String>,
    pub selected_config: usize,
    pub active_config: Option<usize>,
    pub thread_id: Option<i64>,
    pub threads: Vec<DebugThread>,
    pub frames: Vec<StackFrame>,
    pub selected_frame: usize,
    pub scopes: Vec<DebugScope>,
    pub watch: Vec<WatchEntry>,
    /// Debug Console output lines.
    pub output: Vec<String>,
    pub console_input: String,
    pub stop_reason: Option<String>,
    pub exit_text: Option<String>,
    pub show_breakpoints: bool,
    pub show_call_stack: bool,
    pub show_variables: bool,
    pub show_watch: bool,
}

impl Default for DebugState {
    fn default() -> Self {
        DebugState {
            phase: DebugPhase::Idle,
            breakpoints: BreakpointStore::default(),
            configs: Vec::new(),
            configs_error: None,
            selected_config: 0,
            active_config: None,
            thread_id: None,
            threads: Vec::new(),
            frames: Vec::new(),
            selected_frame: 0,
            scopes: Vec::new(),
            watch: Vec::new(),
            output: Vec::new(),
            console_input: String::new(),
            stop_reason: None,
            exit_text: None,
            show_breakpoints: true,
            show_call_stack: true,
            show_variables: true,
            show_watch: true,
        }
    }
}

impl DebugState {
    pub fn is_active(&self) -> bool {
        self.phase.is_active()
    }

    pub fn is_stopped(&self) -> bool {
        self.phase == DebugPhase::Stopped
    }

    pub fn is_running(&self) -> bool {
        self.phase == DebugPhase::Running
    }

    pub fn selected_config(&self) -> Option<&LaunchConfig> {
        self.configs.get(self.selected_config)
    }

    pub fn selected_frame(&self) -> Option<&StackFrame> {
        self.frames.get(self.selected_frame)
    }

    /// `(path, zero-based line)` of the selected stack frame while paused.
    pub fn paused_location(&self) -> Option<(PathBuf, usize)> {
        if self.phase != DebugPhase::Stopped {
            return None;
        }
        let frame = self.selected_frame()?;
        Some((frame.source.clone()?, frame.line))
    }

    /// Clear data that only makes sense while execution is paused.
    pub fn clear_paused(&mut self) {
        self.frames.clear();
        self.selected_frame = 0;
        self.scopes.clear();
        self.stop_reason = None;
    }

    /// Start a fresh session: clear paused state and console output but keep
    /// breakpoints and watch expressions (VS Code keeps both across sessions).
    pub fn begin_session(&mut self, config: usize) {
        self.phase = DebugPhase::Starting;
        self.active_config = Some(config);
        self.thread_id = None;
        self.threads.clear();
        self.frames.clear();
        self.selected_frame = 0;
        self.scopes.clear();
        self.stop_reason = None;
        self.exit_text = None;
        self.console_input.clear();
        self.output.clear();
        self.reset_watch_results();
    }

    /// Return to the non-debugging state after a session ends.
    pub fn end_session(&mut self, natural: bool, message: Option<String>) {
        self.phase = if natural {
            DebugPhase::Terminated
        } else {
            DebugPhase::Idle
        };
        self.active_config = None;
        self.thread_id = None;
        self.threads.clear();
        self.frames.clear();
        self.selected_frame = 0;
        self.scopes.clear();
        self.stop_reason = None;
        self.console_input.clear();
        self.exit_text = message;
    }

    pub fn status_text(&self) -> String {
        match self.phase {
            DebugPhase::Idle => "Debug".to_string(),
            DebugPhase::Starting => "Debug: Starting".to_string(),
            DebugPhase::Running => "Debug: Running".to_string(),
            DebugPhase::Stopped => match self.stop_reason.as_deref() {
                Some(reason) if !reason.is_empty() => format!("Debug: Paused on {reason}"),
                _ => "Debug: Paused".to_string(),
            },
            DebugPhase::Terminated => "Debug: Ended".to_string(),
        }
    }

    /// Add a watch expression; ignores blanks and duplicates.
    pub fn add_watch(&mut self, expression: &str) -> bool {
        let expression = expression.trim();
        if expression.is_empty() || self.watch.iter().any(|w| w.expression == expression) {
            return false;
        }
        self.watch.push(WatchEntry {
            expression: expression.to_string(),
            value: None,
            error: false,
            variables_reference: 0,
            indexed_variables: None,
            named_variables: None,
        });
        true
    }

    pub fn update_watch(&mut self, index: usize, expression: &str) -> Result<(), &'static str> {
        let expression = expression.trim();
        if index >= self.watch.len() {
            return Err("Watch expression not found");
        }
        if expression.is_empty() {
            return Err("Watch expression cannot be empty");
        }
        if self
            .watch
            .iter()
            .enumerate()
            .any(|(i, entry)| i != index && entry.expression == expression)
        {
            return Err("Watch expression already exists");
        }
        self.watch[index].expression = expression.to_string();
        self.watch[index].value = None;
        self.watch[index].error = false;
        self.watch[index].variables_reference = 0;
        self.watch[index].indexed_variables = None;
        self.watch[index].named_variables = None;
        Ok(())
    }

    pub fn remove_watch(&mut self, index: usize) -> bool {
        if index < self.watch.len() {
            self.watch.remove(index);
            true
        } else {
            false
        }
    }

    pub fn reset_watch_results(&mut self) {
        for entry in &mut self.watch {
            entry.value = None;
            entry.error = false;
            entry.variables_reference = 0;
            entry.indexed_variables = None;
            entry.named_variables = None;
        }
    }

    /// Append Debug Console text, stripping ANSI escapes and capping history.
    pub fn push_output(&mut self, text: &str) {
        let clean = strip_ansi(text);
        for line in clean.lines() {
            self.output.push(line.to_string());
        }
        if clean.is_empty() {
            return;
        }
        if clean.ends_with('\n') || clean.ends_with("\r\n") {
            // `lines()` already omitted the trailing empty segment.
        }
        const MAX_OUTPUT_LINES: usize = 2000;
        if self.output.len() > MAX_OUTPUT_LINES {
            let excess = self.output.len() - MAX_OUTPUT_LINES;
            self.output.drain(..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bucode-debug-model-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn breakpoint_store_toggles_sorts_and_verifies() {
        let dir = temp("bp");
        let a = dir.join("a.rs");
        let b = dir.join("b.rs");
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        let mut store = BreakpointStore::default();
        assert!(store.toggle(&a, 4));
        assert!(store.toggle(&a, 1));
        assert!(store.toggle(&b, 0));
        assert!(!store.toggle(&a, 4), "toggling removes");
        assert_eq!(store.len(), 2);
        assert_eq!(store.enabled_lines(&a), vec![1]);
        assert_eq!(store.state_for(&a, 1), Some(true));
        assert_eq!(store.state_for(&a, 4), None);
        assert!(store.set_enabled(&a, 1, false));
        assert!(store.enabled_lines(&a).is_empty());
        assert_eq!(store.state_for(&a, 1), Some(false));
        assert!(store.set_metadata(
            &a,
            1,
            Some("x > 1".into()),
            Some(">= 2".into()),
            Some("x={x}".into()),
        ));
        assert_eq!(store.record_hit(&a, 1), 1);
        assert_eq!(store.record_hit(&a, 1), 2);
        assert_eq!(store.at_line(&a, 1).unwrap().hits, 2);
        assert_eq!(
            store.at_line(&a, 1).unwrap().condition.as_deref(),
            Some("x > 1")
        );
        assert!(store.toggle_inline(&a, 1, 5));
        let inline = store.at_position(&a, 1, Some(5)).unwrap();
        assert_eq!(inline.column, Some(5));
        assert!(inline.is_inline());
        assert_eq!(store.state_for_at(&a, 1, Some(5)), Some(true));
        assert!(store.set_enabled_at(&a, 1, Some(5), false));
        assert_eq!(store.state_for_at(&a, 1, Some(5)), Some(false));
        assert!(store.set_enabled_at(&a, 1, Some(5), true));
        assert_eq!(store.record_hit_at(&a, 1, Some(5)), 1);
        assert_eq!(store.at_position(&a, 1, Some(5)).unwrap().hits, 1);
        assert!(store.remove_at(&a, 1, Some(5)));
        assert!(store.at_position(&a, 1, Some(5)).unwrap().column.is_none());
        store.reset_hits();
        assert_eq!(store.at_line(&a, 1).unwrap().hits, 0);
        store.apply_verified(&a, &[(1, true)]);
        let bp = store.for_path(&a);
        assert_eq!(bp.len(), 1);
        assert!(bp[0].verified);
        let all = store.all();
        assert_eq!(all.len(), 2);
        assert!(all[0].path.ends_with("a.rs"));
        assert!(store.remove(&a, 1));
        assert!(!store.remove(&a, 1));
        assert_eq!(store.len(), 1);
        store.clear();
        assert!(store.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn breakpoint_reconciliation_is_exact_and_clears_omitted_state() {
        let dir = temp("bp-reconcile");
        let a = dir.join("a.rs");
        std::fs::write(&a, "").unwrap();
        let mut store = BreakpointStore::default();
        assert!(store.add(&a, 4));
        assert!(store.add_at(&a, 4, Some(3)));
        assert!(store.add_at(&a, 4, Some(7)));
        assert!(store.add(&a, 9));
        assert!(store.set_dap_id_at(&a, 4, None, 11));
        assert!(store.set_dap_id_at(&a, 4, Some(3), 12));
        assert!(store.set_dap_id_at(&a, 4, Some(7), 13));
        assert!(store.set_dap_id(&a, 9, 14));
        store.apply_verified_entries(
            &a,
            &[
                (4, None, true),
                (4, Some(3), true),
                (4, Some(7), true),
                (9, None, true),
            ],
        );
        for (id, line, column) in [
            (11, 4, None),
            (12, 4, Some(3)),
            (13, 4, Some(7)),
            (14, 9, None),
        ] {
            let bp = store.by_dap_id(id).expect("id maps back");
            assert_eq!(bp.line, line);
            assert_eq!(bp.column, column);
            assert!(bp.verified);
        }
        assert!(store.by_dap_id(99).is_none());

        // Updating only one column on a shared line leaves the other positions
        // unverified and drops their stale adapter ids, while the matched
        // position keeps its id.
        store.apply_verified_entries(&a, &[(4, Some(3), true)]);
        let line_bp = store.at_position(&a, 4, None).unwrap();
        assert!(!line_bp.verified);
        assert_eq!(line_bp.dap_id, None);
        let col7_bp = store.at_position(&a, 4, Some(7)).unwrap();
        assert!(!col7_bp.verified);
        assert_eq!(col7_bp.dap_id, None);
        let line9_bp = store.at_position(&a, 9, None).unwrap();
        assert!(!line9_bp.verified);
        assert_eq!(line9_bp.dap_id, None);
        assert!(store.by_dap_id(11).is_none());
        assert!(store.by_dap_id(13).is_none());
        assert!(store.by_dap_id(14).is_none());
        let inline_bp = store.at_position(&a, 4, Some(3)).unwrap();
        assert!(inline_bp.verified);
        assert_eq!(inline_bp.dap_id, Some(12));

        // A present entry updated as unverified also drops its stale adapter id.
        store.apply_verified_entries(&a, &[(4, Some(3), true), (4, Some(3), false)]);
        let inline_bp = store.at_position(&a, 4, Some(3)).unwrap();
        assert!(!inline_bp.verified);
        assert_eq!(inline_bp.dap_id, None);
        assert!(store.by_dap_id(12).is_none());
        store.apply_verified_entries(&a, &[(4, Some(3), true)]);

        // Line-only reconciliation also clears inline breakpoints.
        store.apply_verified_entries(
            &a,
            &[(4, None, true), (4, Some(3), true), (4, Some(7), true)],
        );
        store.apply_verified(&a, &[(4, true)]);
        assert!(store.at_position(&a, 4, None).unwrap().verified);
        assert!(!store.at_position(&a, 4, Some(3)).unwrap().verified);
        assert!(!store.at_position(&a, 4, Some(7)).unwrap().verified);

        // Metadata edits clear verification and the stale adapter id...
        store.apply_verified_entries(&a, &[(4, Some(3), true)]);
        assert!(store.set_dap_id_at(&a, 4, Some(3), 22));
        assert!(store.set_metadata_at(&a, 4, Some(3), Some("x == 1".into()), None, None));
        let inline_bp = store.at_position(&a, 4, Some(3)).unwrap();
        assert!(!inline_bp.verified);
        assert_eq!(inline_bp.dap_id, None);
        assert!(store.by_dap_id(22).is_none());

        // ...while rewriting equivalent metadata preserves verification and id.
        store.apply_verified_entries(&a, &[(4, Some(3), true)]);
        assert!(store.set_dap_id_at(&a, 4, Some(3), 33));
        assert!(store.set_metadata_at(
            &a,
            4,
            Some(3),
            Some("  x == 1  ".into()),
            Some(String::new()),
            Some("   ".into()),
        ));
        let inline_bp = store.at_position(&a, 4, Some(3)).unwrap();
        assert!(inline_bp.verified);
        assert_eq!(inline_bp.dap_id, Some(33));
        assert_eq!(store.by_dap_id(33).unwrap().dap_id, Some(33));

        // Hit-condition and logpoint edits also invalidate.
        assert!(store.set_metadata_at(
            &a,
            4,
            Some(3),
            Some("x == 1".into()),
            Some("2".into()),
            None,
        ));
        assert!(!store.at_position(&a, 4, Some(3)).unwrap().verified);
        assert!(store.by_dap_id(33).is_none());

        store.apply_verified_entries(&a, &[(4, Some(3), true)]);
        assert!(store.set_dap_id_at(&a, 4, Some(3), 44));
        assert!(store.set_metadata_at(
            &a,
            4,
            Some(3),
            Some("x == 1".into()),
            Some("2".into()),
            Some("x={x}".into()),
        ));
        let inline_bp = store.at_position(&a, 4, Some(3)).unwrap();
        assert!(!inline_bp.verified);
        assert_eq!(inline_bp.dap_id, None);

        store.apply_verified_entries(&a, &[(4, Some(3), true)]);
        assert!(store.set_dap_id_at(&a, 4, Some(3), 45));
        assert!(store.set_metadata_at(
            &a,
            4,
            Some(3),
            Some("x == 1".into()),
            Some("2".into()),
            None,
        ));
        let inline_bp = store.at_position(&a, 4, Some(3)).unwrap();
        assert!(!inline_bp.verified);
        assert_eq!(inline_bp.dap_id, None);

        // Redundant enable calls preserve state; actual toggles clear it.
        store.apply_verified_entries(&a, &[(4, Some(3), true)]);
        assert!(store.set_dap_id_at(&a, 4, Some(3), 55));
        assert!(store.set_enabled_at(&a, 4, Some(3), true));
        let inline_bp = store.at_position(&a, 4, Some(3)).unwrap();
        assert!(inline_bp.verified);
        assert_eq!(inline_bp.dap_id, Some(55));
        assert!(store.set_enabled_at(&a, 4, Some(3), false));
        let inline_bp = store.at_position(&a, 4, Some(3)).unwrap();
        assert!(!inline_bp.enabled);
        assert!(!inline_bp.verified);
        assert_eq!(inline_bp.dap_id, None);
        assert!(store.by_dap_id(55).is_none());

        store.apply_verified_entries(&a, &[(4, Some(3), true)]);
        assert!(store.set_dap_id_at(&a, 4, Some(3), 66));
        assert!(store.set_enabled_at(&a, 4, Some(3), true));
        let inline_bp = store.at_position(&a, 4, Some(3)).unwrap();
        assert!(inline_bp.enabled);
        assert!(!inline_bp.verified);
        assert_eq!(inline_bp.dap_id, None);
        assert!(store.by_dap_id(66).is_none());

        // Line-only reconciliation clears the adapter id when marked unverified.
        store.apply_verified_entries(&a, &[(4, None, true)]);
        assert!(store.set_dap_id_at(&a, 4, None, 70));
        store.apply_verified(&a, &[(4, false)]);
        let line_bp = store.at_position(&a, 4, None).unwrap();
        assert!(!line_bp.verified);
        assert_eq!(line_bp.dap_id, None);
        assert!(store.by_dap_id(70).is_none());

        // An empty response clears pending verification without dropping breakpoints.
        store.apply_verified_entries(&a, &[]);
        assert!(store
            .for_path(&a)
            .iter()
            .all(|bp| !bp.verified && bp.dap_id.is_none()));
        assert_eq!(store.len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn breakpoint_store_missing_entries_and_fallbacks_are_safe() {
        let dir = temp("bp-edge");
        let a = dir.join("a.rs");
        let missing = dir.join("missing.rs");
        std::fs::write(&a, "").unwrap();
        let mut store = BreakpointStore::default();

        // Operations on unknown paths/positions are no-ops and never panic.
        assert!(!store.set_enabled_at(&missing, 2, Some(1), false));
        assert!(!store.set_metadata_at(&missing, 2, Some(1), Some("x".into()), None, None,));
        assert!(!store.set_dap_id_at(&missing, 2, Some(1), 1));
        assert!(!store.remove_at(&missing, 2, Some(1)));
        assert_eq!(store.record_hit_at(&missing, 2, Some(1)), 0);
        assert_eq!(store.state_for_at(&missing, 2, Some(1)), None);
        assert!(store.at_position(&missing, 2, Some(1)).is_none());
        assert!(store.by_dap_id(1).is_none());
        assert!(store.for_path(&missing).is_empty());
        assert!(store.enabled_breakpoints(&missing).is_empty());
        assert!(store.enabled_lines(&missing).is_empty());
        store.apply_verified_entries(&missing, &[(2, Some(1), true)]);
        store.apply_verified(&missing, &[(2, true)]);
        assert!(store.is_empty());

        // Same-line fallback order: exact column, line breakpoint, any on line.
        assert!(store.add_at(&a, 5, Some(8)));
        assert!(store.add_at(&a, 5, Some(2)));
        assert!(store.add(&a, 5));
        assert!(store.add_at(&a, 6, Some(4)));
        assert!(!store.add_at(&a, 5, Some(8)), "duplicates rejected");
        let exact = store.at_position(&a, 5, Some(8)).unwrap();
        assert_eq!(exact.column, Some(8));
        let fallback_line = store.at_position(&a, 5, Some(5)).unwrap();
        assert_eq!(fallback_line.column, None);
        let inline_only = store.at_position(&a, 6, Some(9)).unwrap();
        assert_eq!(inline_only.column, Some(4));
        assert!(store.at_position(&a, 7, Some(0)).is_none());

        // Stored breakpoints sort line-first, with the line breakpoint before
        // inline columns.
        let columns: Vec<Option<usize>> = store.for_path(&a).iter().map(|bp| bp.column).collect();
        assert_eq!(columns, vec![None, Some(2), Some(8), Some(4)]);

        // Unknown positions within a known file are safe no-ops.
        assert!(!store.set_enabled_at(&a, 5, Some(9), false));
        assert!(!store.set_metadata_at(&a, 5, Some(9), Some("x".into()), None, None));
        assert!(!store.set_dap_id_at(&a, 5, Some(9), 2));
        assert_eq!(store.record_hit_at(&a, 5, Some(9)), 0);
        assert_eq!(store.state_for_at(&a, 5, Some(9)), None);

        // Hit counters saturate instead of overflowing.
        let canonical = a.canonicalize().unwrap();
        store.by_path.get_mut(&canonical).unwrap()[0].hits = u64::MAX;
        assert_eq!(store.record_hit_at(&a, 5, None), u64::MAX);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_configs_parse_jsonc_and_resolve_variables() {
        let dir = temp("launch");
        let file = dir.join("src").join("main.rs");
        let text = r#"{
            // comment
            "version": "0.2.0",
            "configurations": [
                {
                    "name": "Debug Rust",
                    "type": "lldb",
                    "request": "launch",
                    "program": "${workspaceFolder}/target/debug/app",
                    "args": ["--file", "${relativeFile}", "${unknown}"],
                    "cwd": "${fileDirname}",
                    "env": { "APP_FILE": "${fileBasename}", "COUNT": "2" },
                    "debugAdapterCommand": ["lldb-dap", "--stdio"],
                },
                { "name": "Attach", "type": "mock", "request": "attach" },
            ],
        }"#;
        let configs = parse_launch_configs(text).unwrap();
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].name, "Debug Rust");
        assert_eq!(configs[0].debug_type, "lldb");
        assert_eq!(configs[1].request, "attach");
        let resolved = resolve_launch_config(&configs[0], Some(&dir), Some(&file));
        assert_eq!(
            resolved.raw["program"],
            format!("{}/target/debug/app", dir.display())
        );
        assert_eq!(resolved.raw["args"][1], "src/main.rs");
        assert_eq!(resolved.raw["args"][2], "${unknown}");
        assert_eq!(resolved.raw["cwd"], dir.join("src").display().to_string());
        assert_eq!(resolved.raw["env"]["APP_FILE"], "main.rs");
        assert_eq!(
            adapter_command_from_raw(&resolved.raw).unwrap(),
            vec!["lldb-dap".to_string(), "--stdio".to_string()]
        );
        let args = launch_request_arguments(&resolved.raw);
        assert!(args.get("debugAdapterCommand").is_none());
        assert_eq!(args["type"], "lldb");
        assert_eq!(config_cwd(&resolved.raw), Some(dir.join("src")));
        assert_eq!(
            adapter_env(&resolved.raw)[0],
            ("APP_FILE".to_string(), "main.rs".to_string())
        );
    }

    #[test]
    fn launch_config_parse_errors_are_specific() {
        assert!(parse_launch_configs("{}")
            .unwrap_err()
            .contains("configurations"));
        assert!(
            parse_launch_configs(r#"{"configurations":[{"type":"mock"}]}"#)
                .unwrap_err()
                .contains("no name")
        );
        assert!(parse_launch_configs(r#"{"configurations":[{"name":"x"}]}"#)
            .unwrap_err()
            .contains("no debugger type"));
        let dir = temp("missing-launch");
        assert!(load_launch_configs(&dir).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dap_payload_parsers_and_ansi_stripping() {
        let threads = parse_threads(&json!({"threads":[{"id":1,"name":"main"}]}));
        assert_eq!(threads[0].name, "main");
        let frames = parse_stack_frames(&json!({
            "stackFrames": [
                {"id":7,"name":"run","source":{"path":"/tmp/a.rs"},"line":4,"column":2},
                {"id":8,"name":"no source","line":1,"column":1}
            ]
        }));
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].id, 7);
        assert_eq!(frames[0].line, 3);
        assert_eq!(frames[0].column, 1);
        assert!(frames[0].source.as_ref().unwrap().ends_with("a.rs"));
        assert!(frames[1].source.is_none());
        let scopes = parse_scopes(&json!({
            "scopes": [{"name":"Locals","variablesReference":10,"expensive":false},
                       {"name":"Globals","variablesReference":20,"expensive":true}]
        }));
        assert_eq!(scopes.len(), 2);
        assert!(scopes[1].expensive);
        let vars = parse_variables(&json!({
            "variables": [{"name":"x","value":"42","type":"int","variablesReference":0,"evaluateName":"x"}]
        }));
        assert_eq!(vars[0].name, "x");
        assert_eq!(vars[0].value, "42");
        assert_eq!(vars[0].type_name.as_deref(), Some("int"));
        assert_eq!(vars[0].evaluate_name.as_deref(), Some("x"));
        assert_eq!(
            parse_evaluate_result(&json!({"result":"43","type":"int"})),
            "43"
        );
        assert_eq!(
            parse_evaluate_result(&json!({"result":null,"value":"v"})),
            "v"
        );
        assert_eq!(
            strip_ansi("\u{1b}[31mred\u{1b}[0m \u{1b}]0;title\u{7}ok"),
            "red ok"
        );
    }

    #[test]
    fn debug_state_session_watch_and_output() {
        let mut state = DebugState::default();
        assert!(!state.is_active());
        state.add_watch(" x ");
        assert!(!state.add_watch("x"));
        assert!(!state.add_watch("  "));
        state.watch[0].value = Some("1".into());
        state.watch[0].variables_reference = 9;
        state.watch[0].indexed_variables = Some(2);
        state.watch[0].named_variables = Some(3);
        state.begin_session(2);
        assert_eq!(state.phase, DebugPhase::Starting);
        assert_eq!(state.active_config, Some(2));
        assert!(state.watch[0].value.is_none());
        assert_eq!(state.watch[0].variables_reference, 0);
        assert_eq!(state.watch[0].indexed_variables, None);
        assert_eq!(state.watch[0].named_variables, None);
        state.push_output("\u{1b}[32mhello\u{1b}[0m\nworld\r\n");
        assert_eq!(state.output, vec!["hello".to_string(), "world".to_string()]);
        state.phase = DebugPhase::Stopped;
        state.frames.push(StackFrame {
            id: 1,
            name: "f".into(),
            source: Some(PathBuf::from("/tmp/x.rs")),
            line: 5,
            column: 0,
        });
        assert_eq!(
            state.paused_location(),
            Some((PathBuf::from("/tmp/x.rs"), 5))
        );
        assert_eq!(state.status_text(), "Debug: Paused");
        state.stop_reason = Some("breakpoint".into());
        assert_eq!(state.status_text(), "Debug: Paused on breakpoint");
        state.end_session(true, Some("done".into()));
        assert_eq!(state.phase, DebugPhase::Terminated);
        assert!(state.paused_location().is_none());
        assert!(state.remove_watch(0));
        assert!(!state.remove_watch(0));
    }
}
