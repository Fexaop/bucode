//! Launch configuration parsing for the built-in debugger.
//!
//! VS Code stores launch configurations in `.vscode/launch.json`; bucode also
//! accepts `.bucode/launch.json` (same format, higher priority for matching
//! names). The parser is JSONC-tolerant via the shared settings helper.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::settings::parse_jsonc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchInputOption {
    pub label: String,
    pub value: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LaunchInput {
    pub id: String,
    /// `promptString`, `pickString`, or `command`.
    pub kind: String,
    pub description: Option<String>,
    pub default: Option<String>,
    pub password: bool,
    pub options: Vec<LaunchInputOption>,
    pub command: Option<String>,
    pub args: Value,
    pub source: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct LaunchWorkspace {
    pub configurations: Vec<LaunchConfig>,
    pub inputs: Vec<LaunchInput>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LaunchConfig {
    pub name: String,
    /// Debug adapter type, e.g. `python`, `cppdbg`, `gdb`, or a custom type.
    pub kind: String,
    /// `launch` or `attach` (or `compound` for compounds).
    pub request: String,
    pub program: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    /// Explicit adapter command. When empty the workbench infers one from
    /// `kind` (for example `gdb -i=dap`).
    pub adapter_command: Vec<String>,
    pub stop_on_entry: bool,
    /// Original configuration object, forwarded to the adapter's launch
    /// request with resolved fields merged in.
    pub raw: Value,
    /// File that defined this configuration.
    pub source: Option<PathBuf>,
    /// Member configuration names for a compound launch.
    pub compound: Vec<String>,
    /// Whether the compound stops all sessions when one ends.
    pub stop_all: bool,
    /// Optional compound preLaunchTask field.
    pub pre_launch_task: Option<String>,
    /// True once workspace variables and inputs have been substituted, so
    /// `launch_arguments` does not expand literal `${...}` text that came from
    /// an input value a second time.
    variables_resolved: bool,
}

impl LaunchConfig {
    pub fn is_compound(&self) -> bool {
        self.request == "compound" || !self.compound.is_empty()
    }

    pub fn is_variables_resolved(&self) -> bool {
        self.variables_resolved
    }

    pub fn mark_variables_resolved(&mut self) {
        self.variables_resolved = true;
    }
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn string_map(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(Value::Object(map)) = value {
        for (k, v) in map {
            let text = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => continue,
            };
            out.insert(k.clone(), text);
        }
    }
    out
}

fn parse_one(value: &Value, source: Option<&Path>) -> Option<LaunchConfig> {
    let obj = value.as_object()?;
    let name = obj
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Launch")
        .to_string();
    let kind = obj
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("bucode")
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
    let cwd = obj
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let adapter_command = string_list(
        obj.get("debugAdapterCommand")
            .or_else(|| obj.get("dapCommand"))
            .or_else(|| obj.get("adapterCommand")),
    );
    let stop_on_entry = obj
        .get("stopOnEntry")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Some(LaunchConfig {
        name,
        kind,
        request,
        program,
        args: string_list(obj.get("args")),
        cwd,
        env: string_map(obj.get("env")),
        adapter_command,
        stop_on_entry,
        raw: value.clone(),
        source: source.map(Path::to_path_buf),
        compound: Vec::new(),
        stop_all: false,
        pre_launch_task: obj
            .get("preLaunchTask")
            .and_then(Value::as_str)
            .map(str::to_string),
        variables_resolved: false,
    })
}

fn scalar_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

pub(crate) fn parse_input(value: &Value, source: Option<&Path>) -> Option<LaunchInput> {
    let obj = value.as_object()?;
    let id = obj.get("id").and_then(Value::as_str)?.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let kind = obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("promptString")
        .to_string();
    let description = obj
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    let default = obj.get("default").and_then(scalar_string);
    let password = obj
        .get("password")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut options = Vec::new();
    if let Some(items) = obj.get("options").and_then(Value::as_array) {
        for item in items {
            match item {
                Value::String(text) => options.push(LaunchInputOption {
                    label: text.clone(),
                    value: text.clone(),
                    description: None,
                }),
                Value::Object(map) => {
                    let raw_label = map.get("label").and_then(scalar_string);
                    let raw_value = map.get("value").and_then(scalar_string);
                    let label = raw_label
                        .clone()
                        .or_else(|| raw_value.clone())
                        .unwrap_or_default();
                    if label.is_empty() {
                        continue;
                    }
                    options.push(LaunchInputOption {
                        value: raw_value.unwrap_or_else(|| label.clone()),
                        label,
                        description: map
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                }
                _ => {}
            }
        }
    }
    Some(LaunchInput {
        id,
        kind,
        description,
        default,
        password,
        options,
        command: obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_string),
        args: obj.get("args").cloned().unwrap_or(Value::Null),
        source: source.map(Path::to_path_buf),
    })
}

fn parse_compound(value: &Value, source: Option<&Path>) -> Option<LaunchConfig> {
    let obj = value.as_object()?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("Compound")
        .to_string();
    Some(LaunchConfig {
        name,
        kind: "compound".to_string(),
        request: "compound".to_string(),
        program: None,
        args: Vec::new(),
        cwd: None,
        env: BTreeMap::new(),
        adapter_command: Vec::new(),
        stop_on_entry: false,
        raw: value.clone(),
        source: source.map(Path::to_path_buf),
        compound: string_list(obj.get("configurations")),
        stop_all: obj
            .get("stopAll")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        pre_launch_task: obj
            .get("preLaunchTask")
            .and_then(Value::as_str)
            .map(str::to_string),
        variables_resolved: false,
    })
}

/// Parse a single configuration object. Objects with a `configurations` array
/// (or `type`/`request` equal to `compound`) are parsed as compounds, matching
/// entries in a launch file's `compounds` array; all other objects are parsed
/// as normal launch/attach configurations.
pub fn parse_configuration_value(value: &Value, source: Option<&Path>) -> Option<LaunchConfig> {
    let obj = value.as_object()?;
    let is_compound = obj.contains_key("configurations")
        || obj.get("type").and_then(Value::as_str) == Some("compound")
        || obj.get("request").and_then(Value::as_str) == Some("compound");
    if is_compound {
        parse_compound(value, source)
    } else {
        parse_one(value, source)
    }
}

/// Parse a JSONC launch file into configurations (including compounds) and
/// input definitions.
pub fn parse_launch_file(
    text: &str,
    source: Option<&Path>,
) -> Result<LaunchWorkspace, String> {
    let value = parse_jsonc(text).map_err(|e| format!("{e}"))?;
    let mut configurations = if let Some(list) =
        value.get("configurations").and_then(|v| v.as_array())
    {
        list.iter()
            .filter_map(|v| parse_configuration_value(v, source))
            .collect::<Vec<_>>()
    } else if value.is_object() && value.get("name").is_some() {
        parse_configuration_value(&value, source)
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    if let Some(list) = value.get("compounds").and_then(|v| v.as_array()) {
        configurations.extend(list.iter().filter_map(|v| parse_compound(v, source)));
    }
    let inputs = value
        .get("inputs")
        .and_then(|v| v.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|v| parse_input(v, source))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(LaunchWorkspace {
        configurations,
        inputs,
    })
}

/// Parse a JSONC launch file body.
pub fn parse_launch_json(text: &str, source: Option<&Path>) -> Result<Vec<LaunchConfig>, String> {
    parse_launch_file(text, source).map(|workspace| workspace.configurations)
}

/// Load launch configurations, compounds, and inputs from
/// `.vscode/launch.json` followed by `.bucode/launch.json`. Entries with the
/// same name/id in `.bucode` win.
pub fn load_launch_workspace(root: &Path) -> (LaunchWorkspace, Option<String>) {
    let candidates = [
        root.join(".vscode").join("launch.json"),
        root.join(".bucode").join("launch.json"),
    ];
    let mut workspace = LaunchWorkspace::default();
    let mut error: Option<String> = None;
    for path in candidates {
        let Ok(text) = super::read_text_file_limited(&path, super::MAX_WORKSPACE_TEXT_BYTES)
        else {
            continue;
        };
        match parse_launch_file(&text, Some(&path)) {
            Ok(parsed) => {
                for cfg in parsed.configurations {
                    if let Some(pos) = workspace
                        .configurations
                        .iter()
                        .position(|c| c.name == cfg.name)
                    {
                        workspace.configurations[pos] = cfg;
                    } else {
                        workspace.configurations.push(cfg);
                    }
                }
                for input in parsed.inputs {
                    if let Some(pos) =
                        workspace.inputs.iter().position(|i| i.id == input.id)
                    {
                        workspace.inputs[pos] = input;
                    } else {
                        workspace.inputs.push(input);
                    }
                }
            }
            Err(e) => {
                error = Some(format!("{}: {e}", path.display()));
            }
        }
    }
    (workspace, error)
}

/// Load launch configurations (including compounds) from `.vscode/launch.json`
/// followed by `.bucode/launch.json`. Entries with the same name in `.bucode`
/// win.
pub fn load_launch_configs(root: &Path) -> (Vec<LaunchConfig>, Option<String>) {
    let (workspace, error) = load_launch_workspace(root);
    (workspace.configurations, error)
}

struct VariableContext<'a> {
    workspace: Option<&'a Path>,
    file: Option<&'a Path>,
    inputs: Option<&'a BTreeMap<String, String>>,
}

fn variable_value(name: &str, ctx: &VariableContext<'_>) -> Option<String> {
    let path_str = |p: &Path| p.to_string_lossy().into_owned();
    match name {
        "workspaceFolder" | "workspaceRoot" => ctx.workspace.map(path_str),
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
        other => {
            if let Some(key) = other.strip_prefix("env:") {
                std::env::var(key).ok()
            } else if let Some(id) = other.strip_prefix("input:") {
                ctx.inputs.and_then(|inputs| inputs.get(id.trim()).cloned())
            } else {
                None
            }
        }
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
        Value::Array(items) => Value::Array(items.iter().map(|item| resolve_value(item, ctx)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), resolve_value(v, ctx)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Resolve VS Code launch variables (`${workspaceFolder}`, `${file}`,
/// `${relativeFile}`, `${fileBasename}`, `${fileDirname}`, `${env:NAME}`, ...)
/// in a string. Unknown variables stay literal.
pub fn substitute_launch_vars(
    text: &str,
    workspace_root: Option<&Path>,
    active_file: Option<&Path>,
) -> String {
    let ctx = VariableContext {
        workspace: workspace_root,
        file: active_file,
        inputs: None,
    };
    resolve_string(text, &ctx)
}

/// Like [`substitute_launch_vars`], also resolving `${input:id}` placeholders
/// from a previously prompted input map.
pub fn substitute_launch_vars_with_inputs(
    text: &str,
    workspace_root: Option<&Path>,
    active_file: Option<&Path>,
    inputs: &BTreeMap<String, String>,
) -> String {
    let ctx = VariableContext {
        workspace: workspace_root,
        file: active_file,
        inputs: Some(inputs),
    };
    resolve_string(text, &ctx)
}

/// Collect `${input:id}` placeholders from a string in encounter order,
/// deduplicated via `seen`.
pub(crate) fn collect_input_refs(
    text: &str,
    out: &mut Vec<String>,
    seen: &mut BTreeSet<String>,
) {
    let mut rest = text;
    while let Some(start) = rest.find("${input:") {
        let after = &rest[start + "${input:".len()..];
        let Some(end) = after.find('}') else {
            break;
        };
        let id = after[..end].trim().to_string();
        if !id.is_empty() && seen.insert(id.clone()) {
            out.push(id);
        }
        rest = &after[end + 1..];
    }
}

fn walk_input_refs(
    value: &Value,
    out: &mut Vec<String>,
    seen: &mut BTreeSet<String>,
) {
    match value {
        Value::String(text) => collect_input_refs(text, out, seen),
        Value::Array(items) => {
            for item in items {
                walk_input_refs(item, out, seen);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                walk_input_refs(item, out, seen);
            }
        }
        _ => {}
    }
}

/// Placeholder input ids referenced by a configuration, in encounter order and
/// deduplicated.
pub fn config_input_refs(config: &LaunchConfig) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for part in &config.adapter_command {
        collect_input_refs(part, &mut out, &mut seen);
    }
    if let Some(program) = &config.program {
        collect_input_refs(program, &mut out, &mut seen);
    }
    for arg in &config.args {
        collect_input_refs(arg, &mut out, &mut seen);
    }
    if let Some(cwd) = &config.cwd {
        collect_input_refs(cwd, &mut out, &mut seen);
    }
    for value in config.env.values() {
        collect_input_refs(value, &mut out, &mut seen);
    }
    for member in &config.compound {
        collect_input_refs(member, &mut out, &mut seen);
    }
    walk_input_refs(&config.raw, &mut out, &mut seen);
    out
}

/// Resolve workspace variables and `${input:id}` values inside an arbitrary
/// JSON value (used for command-input arguments).
pub fn resolve_launch_value(
    value: &Value,
    workspace_root: Option<&Path>,
    active_file: Option<&Path>,
    inputs: &BTreeMap<String, String>,
) -> Value {
    let ctx = VariableContext {
        workspace: workspace_root,
        file: active_file,
        inputs: Some(inputs),
    };
    resolve_value(value, &ctx)
}

/// Resolve workspace variables and `${input:id}` values across all fields of a
/// launch configuration before starting it.
pub fn resolve_launch_config(
    config: &LaunchConfig,
    workspace_root: Option<&Path>,
    active_file: Option<&Path>,
    inputs: &BTreeMap<String, String>,
) -> LaunchConfig {
    if config.variables_resolved {
        return config.clone();
    }
    let ctx = VariableContext {
        workspace: workspace_root,
        file: active_file,
        inputs: Some(inputs),
    };
    let sub = |text: &str| resolve_string(text, &ctx);
    LaunchConfig {
        name: sub(&config.name),
        kind: sub(&config.kind),
        request: sub(&config.request),
        program: config.program.as_deref().map(sub),
        args: config.args.iter().map(|arg| sub(arg)).collect(),
        cwd: config.cwd.as_deref().map(sub),
        env: config
            .env
            .iter()
            .map(|(key, value)| (key.clone(), sub(value)))
            .collect(),
        adapter_command: config.adapter_command.iter().map(|part| sub(part)).collect(),
        stop_on_entry: config.stop_on_entry,
        raw: resolve_value(&config.raw, &ctx),
        source: config.source.clone(),
        compound: config.compound.iter().map(|name| sub(name)).collect(),
        stop_all: config.stop_all,
        pre_launch_task: config.pre_launch_task.as_deref().map(sub),
        variables_resolved: true,
    }
}

/// Infer a debug adapter command from the launch configuration type when no
/// explicit `debugAdapterCommand` was supplied.
pub fn infer_adapter_command(kind: &str) -> Result<Vec<String>, String> {
    let lower = kind.to_ascii_lowercase();
    match lower.as_str() {
        "gdb" | "cppdbg" | "cppdbg-mi" | "c" | "cpp" | "rust" => {
            Ok(vec!["gdb".to_string(), "-i=dap".to_string()])
        }
        "python" | "debugpy" => {
            Ok(vec!["python3".to_string(), "-m".to_string(), "debugpy.adapter".to_string()])
        }
        "lldb" | "lldb-dap" => Ok(vec!["lldb-dap".to_string()]),
        "delve" | "go" => Ok(vec!["dlv".to_string(), "dap".to_string()]),
        _ => Err(format!(
            "No debug adapter command for type '{kind}'. Add \"debugAdapterCommand\" to launch.json."
        )),
    }
}

/// Build the DAP `launch`/`attach` arguments object, substituting workspace
/// variables and preserving extra fields from launch.json.
pub fn launch_arguments(
    config: &LaunchConfig,
    workspace_root: Option<&Path>,
    active_file: Option<&Path>,
    no_debug: bool,
) -> Value {
    // `resolve_launch_config` has already substituted every field (including
    // values supplied by inputs). Re-running substitution here would expand
    // literal `${...}` text that an input value was meant to pass through.
    let already_resolved = config.variables_resolved;
    let sub = |s: &str| {
        if already_resolved {
            s.to_string()
        } else {
            substitute_launch_vars(s, workspace_root, active_file)
        }
    };
    let ctx = VariableContext {
        workspace: workspace_root,
        file: active_file,
        inputs: None,
    };
    let resolved_raw = if already_resolved {
        config.raw.clone()
    } else {
        resolve_value(&config.raw, &ctx)
    };
    let mut map: Map<String, Value> = resolved_raw
        .as_object()
        .cloned()
        .unwrap_or_default();
    // Do not leak editor-only extension fields to the adapter.
    map.remove("debugAdapterCommand");
    map.remove("dapCommand");
    map.remove("adapterCommand");
    map.insert("name".into(), Value::String(config.name.clone()));
    map.insert("type".into(), Value::String(config.kind.clone()));
    map.insert("request".into(), Value::String(config.request.clone()));
    if let Some(program) = &config.program {
        map.insert("program".into(), Value::String(sub(program)));
    }
    if !config.args.is_empty() {
        map.insert(
            "args".into(),
            Value::Array(
                config
                    .args
                    .iter()
                    .map(|a| Value::String(sub(a)))
                    .collect(),
            ),
        );
    }
    if let Some(cwd) = &config.cwd {
        map.insert("cwd".into(), Value::String(sub(cwd)));
    }
    if !config.env.is_empty() {
        let mut env = Map::new();
        for (k, v) in &config.env {
            env.insert(k.clone(), Value::String(sub(v)));
        }
        map.insert("env".into(), Value::Object(env));
    }
    map.insert("stopOnEntry".into(), Value::Bool(config.stop_on_entry));
    if no_debug {
        map.insert("noDebug".into(), Value::Bool(true));
    }
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_jsonc_configs_and_substitutes_vars() {
        let text = r#"{
            // comment
            "version": "0.2.0",
            "configurations": [
                {
                    "name": "Mock Python",
                    "type": "python",
                    "request": "launch",
                    "program": "${workspaceFolder}/main.py",
                    "args": ["--flag", "${file}"],
                    "env": { "MODE": "debug" },
                    "stopOnEntry": true,
                    "debugAdapterCommand": ["python3", "adapter.py"],
                },
            ],
        }"#;
        let configs = parse_launch_json(text, None).unwrap();
        assert_eq!(configs.len(), 1);
        let cfg = &configs[0];
        assert_eq!(cfg.name, "Mock Python");
        assert_eq!(cfg.kind, "python");
        assert_eq!(cfg.args, vec!["--flag", "${file}"]);
        assert_eq!(cfg.env["MODE"], "debug");
        assert!(cfg.stop_on_entry);
        assert_eq!(cfg.adapter_command, vec!["python3", "adapter.py"]);
        let ws = Path::new("/tmp/project");
        let file = Path::new("/tmp/project/main.py");
        let args = launch_arguments(cfg, Some(ws), Some(file), false);
        assert_eq!(args["program"], "/tmp/project/main.py");
        assert_eq!(args["args"][1], "/tmp/project/main.py");
        assert_eq!(args["program"], "/tmp/project/main.py");
        assert_eq!(args["stopOnEntry"], true);
        assert!(args.get("debugAdapterCommand").is_none());
    }

    #[test]
    fn parses_inline_compound_configuration_value() {
        let value = serde_json::json!({
            "name": "Inline Compound",
            "request": "compound",
            "configurations": ["Alpha", "Beta"],
            "stopAll": true
        });
        let config = parse_configuration_value(&value, None).unwrap();
        assert!(config.is_compound());
        assert_eq!(config.name, "Inline Compound");
        assert_eq!(config.compound, vec!["Alpha", "Beta"]);
        assert!(config.stop_all);
        let normal = parse_configuration_value(
            &serde_json::json!({
                "name": "Inline Launch",
                "type": "mock",
                "request": "attach",
                "program": "main.rs"
            }),
            None,
        )
        .unwrap();
        assert!(!normal.is_compound());
        assert_eq!(normal.request, "attach");
        assert_eq!(normal.kind, "mock");
    }

    #[test]
    fn loads_bucode_launch_overrides() {
        let dir = std::env::temp_dir().join(format!("bucode-launch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::create_dir_all(dir.join(".bucode")).unwrap();
        std::fs::write(
            dir.join(".vscode/launch.json"),
            r#"{"configurations":[{"name":"One","type":"gdb","request":"launch"},{"name":"Two","type":"gdb"}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".bucode/launch.json"),
            r#"{"configurations":[{"name":"Two","type":"python","request":"attach"}]}"#,
        )
        .unwrap();
        let (configs, err) = load_launch_configs(&dir);
        assert!(err.is_none());
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].name, "One");
        assert_eq!(configs[0].kind, "gdb");
        assert_eq!(configs[1].name, "Two");
        assert_eq!(configs[1].kind, "python");
        assert_eq!(configs[1].request, "attach");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn infers_known_adapter_commands() {
        assert_eq!(infer_adapter_command("gdb").unwrap(), vec!["gdb", "-i=dap"]);
        assert!(infer_adapter_command("unknown").is_err());
    }

    #[test]
    fn parses_inputs_compounds_and_resolves_input_vars() {
        let text = r#"{
            "version": "0.2.0",
            "inputs": [
                {
                    "id": "greeting",
                    "type": "promptString",
                    "description": "Greeting",
                    "default": "hello"
                },
                {
                    "id": "mode",
                    "type": "pickString",
                    "options": [
                        "fast",
                        { "label": "Safe", "value": "safe", "description": "Slow path" }
                    ]
                }
            ],
            "configurations": [
                {
                    "name": "App",
                    "type": "mock",
                    "request": "launch",
                    "program": "${workspaceFolder}/app",
                    "args": ["--msg", "${input:greeting}", "--mode", "${input:mode}"],
                    "env": { "MODE": "${input:mode}" }
                }
            ],
            "compounds": [
                {
                    "name": "All",
                    "configurations": ["App"],
                    "stopAll": true
                }
            ]
        }"#;
        let workspace = parse_launch_file(text, None).unwrap();
        assert_eq!(workspace.inputs.len(), 2);
        assert_eq!(workspace.inputs[0].kind, "promptString");
        assert_eq!(workspace.inputs[0].default.as_deref(), Some("hello"));
        assert_eq!(workspace.inputs[1].kind, "pickString");
        assert_eq!(workspace.inputs[1].options.len(), 2);
        assert_eq!(workspace.inputs[1].options[1].value, "safe");
        assert_eq!(
            workspace.inputs[1].options[1].description.as_deref(),
            Some("Slow path")
        );
        assert_eq!(workspace.configurations.len(), 2);
        let app = &workspace.configurations[0];
        assert_eq!(
            config_input_refs(app),
            vec!["greeting".to_string(), "mode".to_string()]
        );
        let compound = &workspace.configurations[1];
        assert!(compound.is_compound());
        assert_eq!(compound.compound, vec!["App"]);
        assert!(compound.stop_all);

        let mut inputs = BTreeMap::new();
        inputs.insert("greeting".to_string(), "hi".to_string());
        inputs.insert("mode".to_string(), "safe".to_string());
        let resolved = resolve_launch_config(
            app,
            Some(Path::new("/tmp/project")),
            None,
            &inputs,
        );
        assert_eq!(resolved.program.as_deref(), Some("/tmp/project/app"));
        assert_eq!(resolved.args, vec!["--msg", "hi", "--mode", "safe"]);
        assert_eq!(resolved.env["MODE"], "safe");
        let args = launch_arguments(
            &resolved,
            Some(Path::new("/tmp/project")),
            None,
            false,
        );
        assert_eq!(args["args"][1], "hi");
        assert_eq!(args["env"]["MODE"], "safe");
        assert_eq!(
            substitute_launch_vars_with_inputs(
                "${input:greeting}-${input:mode}",
                None,
                None,
                &inputs
            ),
            "hi-safe"
        );
    }

    #[test]
    fn resolved_config_is_not_substituted_twice_by_launch_arguments() {
        let text = r#"{
            "inputs": [
                { "id": "dir", "type": "promptString", "default": "${workspaceFolder}/literal" }
            ],
            "configurations": [{
                "name": "App",
                "type": "mock",
                "request": "launch",
                "program": "${input:dir}/bin",
                "args": ["${input:dir}", "${file}"],
                "cwd": "${workspaceFolder}",
                "env": { "DIR": "${input:dir}" }
            }]
        }"#;
        let workspace = parse_launch_file(text, None).unwrap();
        let app = &workspace.configurations[0];
        let mut inputs = BTreeMap::new();
        inputs.insert(
            "dir".to_string(),
            "${workspaceFolder}/literal".to_string(),
        );
        let root = Path::new("/tmp/project");
        let file = Path::new("/tmp/project/main.rs");
        let resolved = resolve_launch_config(app, Some(root), Some(file), &inputs);
        assert_eq!(
            resolved.program.as_deref(),
            Some("${workspaceFolder}/literal/bin")
        );
        let args = launch_arguments(&resolved, Some(root), Some(file), false);
        assert_eq!(args["program"], "${workspaceFolder}/literal/bin");
        assert_eq!(args["args"][0], "${workspaceFolder}/literal");
        // Fields resolved before launch_arguments must also stay as resolved.
        assert_eq!(args["args"][1], "/tmp/project/main.rs");
        assert_eq!(args["cwd"], "/tmp/project");
        assert_eq!(args["env"]["DIR"], "${workspaceFolder}/literal");
        // Extra raw fields are not double-expanded either.
        assert_eq!(args["args"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn resolved_launch_config_resolution_is_idempotent() {
        let mut inputs = BTreeMap::new();
        inputs.insert(
            "dir".to_string(),
            "${workspaceFolder}/literal".to_string(),
        );
        let value = serde_json::json!({
            "name": "App",
            "type": "mock",
            "request": "launch",
            "program": "${input:dir}/bin",
            "args": ["${input:dir}", "${workspaceFolder}/arg"],
            "cwd": "${workspaceFolder}",
            "env": { "DIR": "${input:dir}" }
        });
        let mut config = parse_configuration_value(&value, None).unwrap();
        assert!(!config.is_variables_resolved());
        config.mark_variables_resolved();
        assert!(config.is_variables_resolved());
        let resolved = resolve_launch_config(
            &config,
            Some(Path::new("/tmp/other")),
            Some(Path::new("/tmp/other/main.rs")),
            &inputs,
        );
        assert_eq!(resolved, config);
        assert_eq!(resolved.program.as_deref(), Some("${input:dir}/bin"));
        assert_eq!(resolved.args, vec!["${input:dir}", "${workspaceFolder}/arg"]);
        assert_eq!(resolved.cwd.as_deref(), Some("${workspaceFolder}"));
        assert_eq!(resolved.env["DIR"], "${input:dir}");
    }

    #[test]
    fn inline_compounds_and_trimmed_input_references() {
        let text = r#"{
            "configurations": [
                { "name": "App", "type": "mock", "request": "launch" },
                { "name": "All", "configurations": ["App"], "stopAll": true }
            ]
        }"#;
        let workspace = parse_launch_file(text, None).unwrap();
        let all = workspace
            .configurations
            .iter()
            .find(|config| config.name == "All")
            .unwrap();
        assert!(all.is_compound());
        assert_eq!(all.compound, vec!["App"]);
        assert!(all.stop_all);

        let mut inputs = BTreeMap::new();
        inputs.insert("greeting".to_string(), "hi".to_string());
        assert_eq!(
            substitute_launch_vars_with_inputs(
                "${input: greeting} ${input: greeting}",
                None,
                None,
                &inputs,
            ),
            "hi hi"
        );
    }
}
