//! Launch configuration parsing for the built-in debugger.
//!
//! VS Code stores launch configurations in `.vscode/launch.json`; bucode also
//! accepts `.bucode/launch.json` (same format, higher priority for matching
//! names). The parser is JSONC-tolerant via the shared settings helper.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::settings::parse_jsonc;

#[derive(Clone, Debug, PartialEq)]
pub struct LaunchConfig {
    pub name: String,
    /// Debug adapter type, e.g. `python`, `cppdbg`, `gdb`, or a custom type.
    pub kind: String,
    /// `launch` or `attach`.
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
    })
}

/// Parse a JSONC launch file body.
pub fn parse_launch_json(text: &str, source: Option<&Path>) -> Result<Vec<LaunchConfig>, String> {
    let value = parse_jsonc(text).map_err(|e| format!("{e}"))?;
    let configs = if let Some(list) = value.get("configurations").and_then(|v| v.as_array()) {
        list.iter()
            .filter_map(|v| parse_one(v, source))
            .collect::<Vec<_>>()
    } else if value.is_object() && value.get("name").is_some() {
        parse_one(&value, source).into_iter().collect()
    } else {
        Vec::new()
    };
    Ok(configs)
}

/// Load launch configurations from `.vscode/launch.json` followed by
/// `.bucode/launch.json`. Entries with the same name in `.bucode` win.
pub fn load_launch_configs(root: &Path) -> (Vec<LaunchConfig>, Option<String>) {
    let candidates = [
        root.join(".vscode").join("launch.json"),
        root.join(".bucode").join("launch.json"),
    ];
    let mut configs: Vec<LaunchConfig> = Vec::new();
    let mut error: Option<String> = None;
    for path in candidates {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        match parse_launch_json(&text, Some(&path)) {
            Ok(list) => {
                for cfg in list {
                    if let Some(pos) = configs.iter().position(|c| c.name == cfg.name) {
                        configs[pos] = cfg;
                    } else {
                        configs.push(cfg);
                    }
                }
            }
            Err(e) => {
                error = Some(format!("{}: {e}", path.display()));
            }
        }
    }
    (configs, error)
}

struct VariableContext<'a> {
    workspace: Option<&'a Path>,
    file: Option<&'a Path>,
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
    };
    resolve_string(text, &ctx)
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
    let sub = |s: &str| substitute_launch_vars(s, workspace_root, active_file);
    let ctx = VariableContext {
        workspace: workspace_root,
        file: active_file,
    };
    let resolved_raw = resolve_value(&config.raw, &ctx);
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
}
