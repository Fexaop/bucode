//! Task problem matchers: contributed matcher definitions, line parsing,
//! background begins/ends state and diagnostic extraction.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use fancy_regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use super::launch::{collect_input_refs, parse_input, LaunchInput};
use super::settings::parse_jsonc;

/// Which documents a problem matcher may attach diagnostics to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProblemApplyTo {
    #[default]
    AllDocuments,
    OpenDocuments,
    ClosedDocuments,
}

impl ProblemApplyTo {
    pub fn from_str(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "opendocuments" => Self::OpenDocuments,
            "closeddocuments" => Self::ClosedDocuments,
            _ => Self::AllDocuments,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileLocationDef {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub base: Option<PathBuf>,
    /// `search` kind include directories (defaults to the workspace root).
    #[serde(default)]
    pub include: Vec<PathBuf>,
    /// `search` kind exact directories to skip.
    #[serde(default)]
    pub exclude: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProblemPatternDef {
    #[serde(default)]
    pub regexp: String,
    /// Optional `kind: "file"`/`"location"` from a tasks.json pattern.
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub file: Option<usize>,
    #[serde(default)]
    pub line: Option<usize>,
    #[serde(default)]
    pub column: Option<usize>,
    /// Combined `line`, `line,column` or
    /// `startLine,startColumn,endLine,endColumn` capture.
    #[serde(default)]
    pub location: Option<usize>,
    #[serde(default)]
    pub end_line: Option<usize>,
    #[serde(default)]
    pub end_column: Option<usize>,
    #[serde(default)]
    pub severity: Option<usize>,
    #[serde(default)]
    pub code_index: Option<usize>,
    #[serde(default)]
    pub code_literal: Option<String>,
    #[serde(default)]
    pub message: Option<usize>,
    #[serde(rename = "loop", default)]
    pub loop_pattern: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundDef {
    #[serde(default)]
    pub begins_pattern: String,
    #[serde(default)]
    pub ends_pattern: String,
    #[serde(default)]
    pub active_on_start: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProblemMatcherDef {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub file_location: FileLocationDef,
    #[serde(default)]
    pub pattern: Vec<ProblemPatternDef>,
    #[serde(default)]
    pub background: Option<BackgroundDef>,
    #[serde(default)]
    pub severity: Option<String>,
    /// `allDocuments` (default), `openDocuments` or `closedDocuments`.
    #[serde(default)]
    pub apply_to: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskProblem {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
    pub end_line: Option<usize>,
    pub end_column: Option<usize>,
    pub severity: u8,
    pub message: String,
    pub source: String,
    pub code: Option<String>,
    pub owner: String,
    pub apply_to: ProblemApplyTo,
}

struct CompiledPattern {
    def: ProblemPatternDef,
    regex: Regex,
}

struct CompiledBackground {
    begins: Option<Regex>,
    ends: Option<Regex>,
    active_on_start: bool,
}

#[derive(Clone, Default)]
struct PartialProblem {
    file: Option<String>,
    line: Option<usize>,
    column: Option<usize>,
    end_line: Option<usize>,
    end_column: Option<usize>,
    severity: Option<u8>,
    message: Option<String>,
    code: Option<String>,
}

struct CompiledMatcher {
    owner: String,
    source: String,
    file_kind: String,
    file_base: PathBuf,
    search_include: Vec<PathBuf>,
    search_exclude: Vec<PathBuf>,
    search_cache: HashMap<String, Option<PathBuf>>,
    apply_to: ProblemApplyTo,
    patterns: Vec<CompiledPattern>,
    background: Option<CompiledBackground>,
    active: bool,
    stage: usize,
    partial: PartialProblem,
    default_severity: u8,
}

/// `fileLocation: "search"` resolves an incomplete path by walking the
/// configured include directories (VS Code's deep search) and matching files
/// whose normalized path ends with the reported filename. The walk is bounded
/// so a misconfigured matcher cannot stall the task output reader.
const SEARCH_FILE_ENTRY_LIMIT: usize = 20_000;

fn search_file_location(
    filename: &str,
    include: &[PathBuf],
    exclude: &[PathBuf],
) -> Option<PathBuf> {
    let needle = filename.replace('\\', "/");
    if needle.is_empty() {
        return None;
    }
    let excluded = |dir: &Path| -> bool {
        exclude.iter().any(|skip| {
            let skip = skip.to_string_lossy().replace('\\', "/");
            let dir = dir.to_string_lossy().replace('\\', "/");
            dir == skip
        })
    };
    let mut remaining = SEARCH_FILE_ENTRY_LIMIT;
    for root in include {
        if excluded(root) {
            continue;
        }
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut subdirs = Vec::new();
            for entry in entries.flatten() {
                if remaining == 0 {
                    return None;
                }
                remaining -= 1;
                let path = entry.path();
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    if !excluded(&path) {
                        subdirs.push(path);
                    }
                } else if file_type.is_file() {
                    let full = path.to_string_lossy().replace('\\', "/");
                    if full.ends_with(&needle) {
                        return Some(path);
                    }
                }
            }
            // Reverse so the natural ascending order is visited first with a
            // stack; deterministic across filesystems when sorted.
            subdirs.sort_by(|a, b| b.cmp(a));
            stack.extend(subdirs);
        }
    }
    None
}

fn severity_from_str(value: &str) -> Option<u8> {
    match value.trim().to_ascii_lowercase().as_str() {
        "error" | "fatal" | "err" | "e" | "1" => Some(1),
        "warning" | "warn" | "w" | "2" => Some(2),
        "info" | "information" | "note" | "i" | "3" => Some(3),
        "hint" | "h" | "4" => Some(4),
        _ => None,
    }
}

/// One named task read from `.vscode/tasks.json` (or `.bucode/tasks.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskDefinition {
    pub label: String,
    /// `shell` or `process`.
    pub kind: String,
    pub command_line: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub process: Option<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub shell_path: Option<String>,
    pub shell_args: Vec<String>,
    pub is_background: bool,
    /// Hidden tasks are omitted from pickers but can still be depended on or
    /// referenced by preLaunchTask.
    pub hidden: bool,
    /// Labels of tasks that must run before this task.
    pub depends_on: Vec<String>,
    /// `parallel` (default in tasks.json) or `sequence`.
    pub depends_order: String,
    /// Resolved problem matchers from `tasks.json` `problemMatcher`
    /// declarations/built-ins/inline definitions.
    pub problem_matchers: Vec<ProblemMatcherDef>,
}

impl TaskDefinition {
    /// A compound task only groups its `dependsOn` tasks and has no command of
    /// its own.
    pub fn is_compound(&self) -> bool {
        !self.depends_on.is_empty()
            && self.command_line.is_none()
            && self.command.is_none()
            && self.process.is_none()
    }
}

/// Parsed `tasks.json` content: task definitions plus their shared `inputs`.
#[derive(Clone, Debug, Default)]
pub struct TaskWorkspace {
    pub tasks: Vec<TaskDefinition>,
    pub inputs: Vec<LaunchInput>,
}

/// `${input:id}` placeholders referenced by a task, in encounter order and
/// deduplicated.
pub fn task_input_refs(task: &TaskDefinition) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |text: &str| collect_input_refs(text, &mut out, &mut seen);
    if let Some(command) = &task.command {
        push(command);
    }
    if let Some(command_line) = &task.command_line {
        push(command_line);
    }
    for arg in &task.args {
        push(arg);
    }
    if let Some(cwd) = &task.cwd {
        push(&cwd.to_string_lossy());
    }
    for value in task.env.values() {
        push(value);
    }
    if let Some(shell_path) = &task.shell_path {
        push(shell_path);
    }
    for arg in &task.shell_args {
        push(arg);
    }
    out
}

fn parse_depends_on(value: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |item: &Value| {
        let label = match item {
            Value::String(text) => Some(text.trim()),
            Value::Object(map) => map.get("label").and_then(Value::as_str).map(str::trim),
            _ => None,
        };
        if let Some(label) = label.filter(|label| !label.is_empty()) {
            out.push(label.to_string());
        }
    };
    match value {
        Some(Value::Array(items)) => {
            for item in items {
                push(item);
            }
        }
        Some(other) => push(other),
        None => {}
    }
    out
}

fn task_string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                Value::Bool(flag) => Some(flag.to_string()),
                _ => None,
            })
            .collect(),
        Some(Value::String(text)) => vec![text.clone()],
        _ => Vec::new(),
    }
}

/// Host platform key used to select `windows`/`osx`/`linux` blocks in
/// `.vscode/tasks.json`. The explicit enum keeps parsing deterministic in
/// tests and lets callers reason about all three platforms on any host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskPlatform {
    Windows,
    MacOs,
    Linux,
}

impl TaskPlatform {
    pub fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::MacOs => "osx",
            Self::Linux => "linux",
        }
    }
}

fn task_env_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn capture_index(value: Option<&Value>) -> Option<usize> {
    let index = value?.as_u64()? as usize;
    (index > 0).then_some(index)
}

fn parse_problem_pattern(value: &Value, single: bool) -> Option<ProblemPatternDef> {
    let obj = value.as_object()?;
    let regexp = obj.get("regexp")?.as_str()?.to_string();
    if regexp.is_empty() {
        return None;
    }
    let mut kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .map(|kind| kind.to_ascii_lowercase());
    if single && kind.is_none() {
        kind = Some("location".to_string());
    }
    let mut file = capture_index(obj.get("file"));
    let mut line = capture_index(obj.get("line"));
    let mut column = capture_index(obj.get("column"));
    let location = capture_index(obj.get("location"));
    let end_line = capture_index(obj.get("endLine"));
    let end_column = capture_index(obj.get("endColumn"));
    let mut message = obj
        .get("message")
        .and_then(Value::as_u64)
        .map(|index| index as usize);
    if single {
        // Match VS Code's parser defaults for an inline single-line pattern.
        let is_file_kind = kind.as_deref() == Some("file");
        if file.is_none() {
            file = Some(1);
        }
        if message.is_none() {
            message = Some(0);
        }
        if !is_file_kind && location.is_none() && line.is_none() {
            if line.is_none() {
                line = Some(2);
            }
            if column.is_none() {
                column = Some(3);
            }
        }
    }
    let (code_index, code_literal) = match obj.get("code") {
        Some(Value::Number(number)) => (
            number.as_u64().filter(|index| *index > 0).map(|index| index as usize),
            None,
        ),
        Some(Value::String(text)) if !text.is_empty() => (None, Some(text.clone())),
        _ => (
            capture_index(obj.get("codeIndex")),
            obj.get("codeLiteral")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_string),
        ),
    };
    Some(ProblemPatternDef {
        regexp,
        kind,
        file,
        line,
        column,
        location,
        end_line,
        end_column,
        severity: capture_index(obj.get("severity")),
        code_index,
        code_literal,
        message,
        loop_pattern: obj.get("loop").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// Built-in VS Code problem patterns available through `$name` references in
/// `tasks.json` matchers.
fn builtin_problem_patterns(name: &str) -> Option<Vec<ProblemPatternDef>> {
    let one = |regexp: &str,
               file: Option<usize>,
               line: Option<usize>,
               column: Option<usize>,
               location: Option<usize>,
               severity: Option<usize>,
               code_index: Option<usize>,
               message: Option<usize>,
               loop_pattern: bool| ProblemPatternDef {
        regexp: regexp.to_string(),
        kind: None,
        file,
        line,
        column,
        location,
        end_line: None,
        end_column: None,
        severity,
        code_index,
        code_literal: None,
        message,
        loop_pattern,
    };
    let patterns = match name {
        "msCompile" => vec![one(
            r"^\s*(?:\s*\d+>)?(\S.*?)(?:\((\d+|\d+,\d+|\d+,\d+,\d+,\d+)\))?\s*:\s*(?:(\S+)\s+)?((?:fatal +)?error|warning|info)\s+(\w+\d+)?\s*:\s*(.*)$",
            Some(1),
            None,
            None,
            Some(2),
            Some(4),
            Some(5),
            Some(6),
            false,
        )],
        "gulp-tsc" => vec![one(
            r"^([^\s].*)\((\d+|\d+,\d+|\d+,\d+,\d+,\d+)\):\s+(\d+)\s+(.*)$",
            Some(1),
            None,
            None,
            Some(2),
            None,
            Some(3),
            Some(4),
            false,
        )],
        "cpp" => vec![one(
            r"^(\S.*)\((\d+|\d+,\d+|\d+,\d+,\d+,\d+)\):\s+(error|warning|info)\s+(C\d+)\s*:\s*(.*)$",
            Some(1),
            None,
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            false,
        )],
        "csc" => vec![one(
            r"^(\S.*)\((\d+|\d+,\d+|\d+,\d+,\d+,\d+)\):\s+(error|warning|info)\s+(CS\d+)\s*:\s*(.*)$",
            Some(1),
            None,
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            false,
        )],
        "vb" => vec![one(
            r"^(\S.*)\((\d+|\d+,\d+|\d+,\d+,\d+,\d+)\):\s+(error|warning|info)\s+(BC\d+)\s*:\s*(.*)$",
            Some(1),
            None,
            None,
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            false,
        )],
        "lessCompile" => vec![one(
            r"^\s*(.*) in file (.*) line no. (\d+)$",
            Some(2),
            Some(3),
            None,
            None,
            None,
            None,
            Some(1),
            false,
        )],
        "jshint" => vec![one(
            r"^(.*):\s+line\s+(\d+),\s+col\s+(\d+),\s(.+?)(?:\s+\((\w)(\d+)\))?$",
            Some(1),
            Some(2),
            Some(3),
            None,
            Some(5),
            Some(6),
            Some(4),
            false,
        )],
        "jshint-stylish" => vec![
            one(r"^(.+)$", Some(1), None, None, None, None, None, None, false),
            one(
                r"^\s+line\s+(\d+)\s+col\s+(\d+)\s+(.+?)(?:\s+\((\w)(\d+)\))?$",
                None,
                Some(1),
                Some(2),
                None,
                Some(4),
                Some(5),
                Some(3),
                true,
            ),
        ],
        "eslint-compact" => vec![one(
            r"^(.+):\sline\s(\d+),\scol\s(\d+),\s(Error|Warning|Info)\s-\s(.+)\s\((.+)\)$",
            Some(1),
            Some(2),
            Some(3),
            None,
            Some(4),
            Some(6),
            Some(5),
            false,
        )],
        "eslint-stylish" => vec![
            one(
                r"^((?:[a-zA-Z]:)*[./\\]+.*?)$",
                Some(1),
                None,
                None,
                None,
                None,
                None,
                None,
                false,
            ),
            one(
                r"^\s+(\d+):(\d+)\s+(error|warning|info)\s+(.+?)(?:\s\s+(.*))?$",
                None,
                Some(1),
                Some(2),
                None,
                Some(3),
                Some(5),
                Some(4),
                true,
            ),
        ],
        "go" => vec![one(
            r"^([^:]*: )?((.:)?[^:]*):(\d+)(:(\d+))?: (.*)$",
            Some(2),
            Some(4),
            Some(6),
            None,
            None,
            None,
            Some(7),
            false,
        )],
        _ => return None,
    };
    Some(patterns)
}

fn builtin_problem_matcher(name: &str) -> Option<ProblemMatcherDef> {
    let (owner, source, kind, base, severity, pattern_name) = match name {
        "msCompile" => (
            "msCompile",
            "cpp",
            "absolute",
            Some("${workspaceFolder}"),
            None,
            "msCompile",
        ),
        "lessCompile" => (
            "lessCompile",
            "less",
            "absolute",
            Some("${workspaceFolder}"),
            Some("error"),
            "lessCompile",
        ),
        "gulp-tsc" => (
            "typescript",
            "ts",
            "relative",
            Some("${workspaceFolder}"),
            None,
            "gulp-tsc",
        ),
        "jshint" => (
            "jshint",
            "jshint",
            "absolute",
            Some("${workspaceFolder}"),
            None,
            "jshint",
        ),
        "jshint-stylish" => (
            "jshint",
            "jshint",
            "absolute",
            Some("${workspaceFolder}"),
            None,
            "jshint-stylish",
        ),
        "eslint-compact" => (
            "eslint",
            "eslint",
            "absolute",
            Some("${workspaceFolder}"),
            None,
            "eslint-compact",
        ),
        "eslint-stylish" => (
            "eslint",
            "eslint",
            "absolute",
            Some("${workspaceFolder}"),
            None,
            "eslint-stylish",
        ),
        "go" => (
            "go",
            "go",
            "relative",
            Some("${workspaceFolder}"),
            None,
            "go",
        ),
        _ => return None,
    };
    Some(ProblemMatcherDef {
        name: name.to_string(),
        owner: owner.to_string(),
        source: Some(source.to_string()),
        file_location: FileLocationDef {
            kind: kind.to_string(),
            base: base.map(PathBuf::from),
            include: Vec::new(),
            exclude: Vec::new(),
        },
        pattern: builtin_problem_patterns(pattern_name)?,
        background: None,
        severity: severity.map(str::to_string),
        apply_to: if name == "gulp-tsc" {
            "closedDocuments".to_string()
        } else {
            "allDocuments".to_string()
        },
    })
}

struct ProblemMatcherContext<'a> {
    declares: BTreeMap<String, &'a Value>,
    global: Vec<ProblemMatcherDef>,
}

impl<'a> ProblemMatcherContext<'a> {
    fn from_config(config: &'a Value, platform: TaskPlatform) -> Self {
        let mut declares = BTreeMap::new();
        if let Some(items) = config.get("declares").and_then(Value::as_array) {
            for item in items {
                if let Some(name) = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|name| name.trim().trim_start_matches('$'))
                    .filter(|name| !name.is_empty())
                {
                    declares.insert(name.to_string(), item);
                }
            }
        }
        let mut context = Self {
            declares,
            global: Vec::new(),
        };
        let global_value = config
            .get(platform.key())
            .and_then(Value::as_object)
            .and_then(|obj| obj.get("problemMatcher"))
            .or_else(|| config.get("problemMatcher"));
        if let Some(value) = global_value {
            context.global = context.resolve_task_value(value);
        }
        context
    }

    fn resolve_named(&self, name: &str, depth: usize) -> Option<ProblemMatcherDef> {
        if depth > 16 {
            return None;
        }
        if let Some(def) = builtin_problem_matcher(name) {
            return Some(def);
        }
        let raw = *self.declares.get(name)?;
        if raw.is_object() {
            self.parse_matcher_object(raw, Some(name), depth + 1)
        } else {
            None
        }
    }

    fn resolve_task_value(&self, value: &Value) -> Vec<ProblemMatcherDef> {
        match value {
            Value::String(name) => {
                let Some(key) = name.trim().strip_prefix('$') else {
                    return Vec::new();
                };
                self.resolve_named(key, 0).into_iter().collect()
            }
            Value::Object(_) => self
                .parse_matcher_object(value, None, 0)
                .into_iter()
                .collect(),
            Value::Array(items) => items
                .iter()
                .flat_map(|item| self.resolve_task_value(item))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn parse_matcher_object(
        &self,
        value: &Value,
        name_hint: Option<&str>,
        depth: usize,
    ) -> Option<ProblemMatcherDef> {
        if depth > 16 {
            return None;
        }
        let obj = value.as_object()?;
        let mut def = obj
            .get("base")
            .and_then(Value::as_str)
            .and_then(|base| base.strip_prefix('$'))
            .and_then(|base| self.resolve_named(base.trim(), depth + 1))
            .unwrap_or_default();
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .or(name_hint)
            .map(|name| name.trim().trim_start_matches('$'))
            .unwrap_or("");
        if !name.is_empty() {
            def.name = name.to_string();
        }
        if let Some(owner) = obj.get("owner").and_then(Value::as_str) {
            def.owner = owner.to_string();
        } else if def.owner.is_empty() {
            def.owner = if name.is_empty() {
                "task".to_string()
            } else {
                name.to_string()
            };
        }
        if let Some(source) = obj.get("source").and_then(Value::as_str) {
            def.source = Some(source.to_string());
        }
        if let Some(severity) = obj.get("severity").and_then(Value::as_str) {
            def.severity = Some(severity.to_string());
        }
        if let Some(apply_to) = obj.get("applyTo").and_then(Value::as_str) {
            def.apply_to = apply_to.to_string();
        }
        if let Some(file_location) = obj.get("fileLocation") {
            def.file_location = parse_file_location(file_location);
        } else if def.file_location.kind.is_empty() {
            def.file_location = FileLocationDef {
                kind: "relative".to_string(),
                base: Some(PathBuf::from("${workspaceFolder}")),
                include: Vec::new(),
                exclude: Vec::new(),
            };
        }
        if let Some(pattern) = obj.get("pattern") {
            let patterns = parse_matcher_pattern(pattern);
            if !patterns.is_empty() {
                def.pattern = patterns;
            }
        }
        if let Some(background) = obj
            .get("background")
            .or_else(|| obj.get("watching"))
            .and_then(Value::as_object)
        {
            let regexp_of = |key: &str| {
                background.get(key).and_then(|value| match value {
                    Value::String(text) => Some(text.clone()),
                    Value::Object(map) => map
                        .get("regexp")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    _ => None,
                })
            };
            let begins = regexp_of("beginsPattern").unwrap_or_default();
            let ends = regexp_of("endsPattern").unwrap_or_default();
            if !begins.is_empty() || !ends.is_empty() {
                def.background = Some(BackgroundDef {
                    begins_pattern: begins,
                    ends_pattern: ends,
                    active_on_start: background
                        .get("activeOnStart")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                });
            }
        } else if let (Some(begins), Some(ends)) = (
            obj.get("watchedTaskBeginsRegExp").and_then(Value::as_str),
            obj.get("watchedTaskEndsRegExp").and_then(Value::as_str),
        ) {
            def.background = Some(BackgroundDef {
                begins_pattern: begins.to_string(),
                ends_pattern: ends.to_string(),
                active_on_start: false,
            });
        }
        if def.pattern.is_empty() {
            return None;
        }
        Some(def)
    }
}

fn parse_search_args(value: Option<&Value>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let Some(obj) = value.and_then(Value::as_object) else {
        return (Vec::new(), Vec::new());
    };
    let paths = |key: &str| -> Vec<PathBuf> {
        task_string_list(obj.get(key))
            .into_iter()
            .filter(|item| !item.trim().is_empty())
            .map(PathBuf::from)
            .collect()
    };
    (paths("include"), paths("exclude"))
}

fn parse_file_location(value: &Value) -> FileLocationDef {
    match value {
        Value::String(kind) if !kind.trim().is_empty() => {
            let kind = kind.trim().to_ascii_lowercase();
            let base = matches!(kind.as_str(), "relative" | "autodetect")
                .then(|| PathBuf::from("${workspaceFolder}"));
            let include = (kind == "search")
                .then(|| vec![PathBuf::from("${workspaceFolder}")])
                .unwrap_or_default();
            FileLocationDef {
                kind,
                base,
                include,
                exclude: Vec::new(),
            }
        }
        Value::Array(items) => {
            let kind = items
                .first()
                .and_then(Value::as_str)
                .unwrap_or("relative")
                .trim()
                .to_ascii_lowercase();
            if kind == "search" {
                let (mut include, exclude) = parse_search_args(items.get(1));
                if include.is_empty() {
                    include.push(PathBuf::from("${workspaceFolder}"));
                }
                return FileLocationDef {
                    kind,
                    base: None,
                    include,
                    exclude,
                };
            }
            let base = items
                .get(1)
                .and_then(Value::as_str)
                .filter(|base| !base.is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    matches!(kind.as_str(), "relative" | "autodetect")
                        .then(|| PathBuf::from("${workspaceFolder}"))
                });
            FileLocationDef {
                kind,
                base,
                include: Vec::new(),
                exclude: Vec::new(),
            }
        }
        Value::Object(obj) => {
            let kind = obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("relative")
                .trim()
                .to_ascii_lowercase();
            let base = obj
                .get("base")
                .and_then(Value::as_str)
                .filter(|base| !base.is_empty())
                .map(PathBuf::from);
            let (mut include, exclude) = parse_search_args(Some(value));
            if kind == "search" && include.is_empty() {
                include.push(PathBuf::from("${workspaceFolder}"));
            }
            FileLocationDef {
                kind,
                base,
                include,
                exclude,
            }
        }
        _ => FileLocationDef::default(),
    }
}

fn parse_matcher_pattern(value: &Value) -> Vec<ProblemPatternDef> {
    match value {
        Value::String(name) => name
            .trim()
            .strip_prefix('$')
            .and_then(builtin_problem_patterns)
            .unwrap_or_default(),
        Value::Object(_) => parse_problem_pattern(value, true)
            .into_iter()
            .collect(),
        Value::Array(items) => {
            let single = items.len() <= 1;
            items
                .iter()
                .filter_map(|item| match item {
                    Value::String(name) => name
                        .trim()
                        .strip_prefix('$')
                        .and_then(builtin_problem_patterns),
                    _ => parse_problem_pattern(item, single).map(|pattern| vec![pattern]),
                })
                .flatten()
                .collect()
        }
        _ => Vec::new(),
    }
}

fn parse_task_definition(
    value: &Value,
    platform: TaskPlatform,
    matchers: &ProblemMatcherContext<'_>,
) -> Option<TaskDefinition> {
    let obj = value.as_object()?;
    let hidden = obj
        .get("hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let label = obj
        .get("label")
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())?
        .to_string();
    let kind = match obj
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("shell")
        .to_ascii_lowercase()
        .as_str()
    {
        "process" => "process".to_string(),
        _ => "shell".to_string(),
    };
    let command = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::to_string);
    let args = task_string_list(obj.get("args"));
    let options = obj.get("options").and_then(Value::as_object);
    let cwd = options
        .and_then(|opts| opts.get("cwd"))
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty())
        .map(PathBuf::from);
    let env = options
        .and_then(|opts| opts.get("env"))
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    task_env_string(value).map(|text| (key.clone(), text))
                })
                .collect()
        })
        .unwrap_or_default();
    let shell_value = options
        .and_then(|opts| opts.get("shell").or_else(|| opts.get("shellPath")));
    let shell_path = match shell_value {
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.clone()),
        Some(Value::Object(map)) => map
            .get("executable")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        _ => None,
    };
    let shell_args = match shell_value {
        Some(Value::Object(map)) => task_string_list(map.get("args")),
        _ => Vec::new(),
    };
    let is_background = obj
        .get("isBackground")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let depends_on = parse_depends_on(obj.get("dependsOn"));
    let depends_order = obj
        .get("dependsOrder")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|order| !order.is_empty())
        .unwrap_or("parallel")
        .to_ascii_lowercase();
    let platform_overrides = obj.get(platform.key()).and_then(Value::as_object);
    let matcher_value = platform_overrides
        .and_then(|overrides| overrides.get("problemMatcher"))
        .or_else(|| obj.get("problemMatcher"));
    let problem_matchers = match matcher_value {
        Some(value) => matchers.resolve_task_value(value),
        None => matchers.global.clone(),
    };
    let mut task = TaskDefinition {
        label,
        kind,
        command_line: None,
        command,
        args,
        process: None,
        cwd,
        env,
        shell_path,
        shell_args,
        is_background,
        hidden,
        depends_on,
        depends_order,
        problem_matchers,
    };
    if let Some(overrides) = platform_overrides {
        apply_platform_override(&mut task, overrides);
    }
    Some(task)
}

/// Apply VS Code's per-task platform override semantics: `command`, `type`
/// and `args` replace the base values, while `options` merges (`cwd` and
/// `shell` fields override individually, `env` entries merge over the base).
fn apply_platform_override(task: &mut TaskDefinition, overrides: &serde_json::Map<String, Value>) {
    if let Some(kind) = overrides
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
    {
        if kind == "process" {
            task.kind = "process".to_string();
        } else if kind == "shell" {
            task.kind = "shell".to_string();
        }
    }
    if let Some(command) = overrides.get("command").and_then(Value::as_str) {
        task.command = Some(command.to_string());
    }
    if overrides.contains_key("args") {
        task.args = task_string_list(overrides.get("args"));
    }
    let Some(options) = overrides.get("options").and_then(Value::as_object) else {
        return;
    };
    if let Some(cwd) = options
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty())
    {
        task.cwd = Some(PathBuf::from(cwd));
    }
    if let Some(env) = options.get("env").and_then(Value::as_object) {
        for (key, value) in env {
            if let Some(text) = task_env_string(value) {
                task.env.insert(key.clone(), text);
            }
        }
    }
    match options.get("shell").or_else(|| options.get("shellPath")) {
        Some(Value::String(text)) if !text.trim().is_empty() => {
            task.shell_path = Some(text.clone());
        }
        Some(Value::Object(map)) => {
            if let Some(executable) = map
                .get("executable")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                task.shell_path = Some(executable.to_string());
            }
            if map.contains_key("args") {
                task.shell_args = task_string_list(map.get("args"));
            }
        }
        _ => {}
    }
}

/// Parse a JSONC `tasks.json` file for the current host platform.
pub fn parse_tasks_json(text: &str) -> Result<Vec<TaskDefinition>, String> {
    parse_tasks_json_for_platform(text, TaskPlatform::current())
}

/// Parse a JSONC `tasks.json` file while selecting a fixed platform override.
pub fn parse_tasks_json_for_platform(
    text: &str,
    platform: TaskPlatform,
) -> Result<Vec<TaskDefinition>, String> {
    Ok(parse_tasks_workspace_for_platform(text, platform, None)?.tasks)
}

/// Parse a JSONC `tasks.json` file into tasks and shared input definitions.
pub fn parse_tasks_workspace(
    text: &str,
    source: Option<&Path>,
) -> Result<TaskWorkspace, String> {
    parse_tasks_workspace_for_platform(text, TaskPlatform::current(), source)
}

/// Parse tasks and inputs while selecting a fixed platform override.
pub fn parse_tasks_workspace_for_platform(
    text: &str,
    platform: TaskPlatform,
    source: Option<&Path>,
) -> Result<TaskWorkspace, String> {
    let value = parse_jsonc(text).map_err(|e| format!("{e}"))?;
    let matchers = ProblemMatcherContext::from_config(&value, platform);
    let mut tasks = value
        .get("tasks")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| parse_task_definition(item, platform, &matchers))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // Legacy top-level platform task blocks override tasks by label and add
    // any platform-only entries, matching VS Code's legacy task assignment.
    if let Some(platform_tasks) = value
        .get(platform.key())
        .and_then(Value::as_object)
        .and_then(|platform| platform.get("tasks"))
        .and_then(Value::as_array)
    {
        for task in platform_tasks
            .iter()
            .filter_map(|item| parse_task_definition(item, platform, &matchers))
        {
            if let Some(existing) = tasks.iter_mut().find(|item| item.label == task.label) {
                *existing = task;
            } else {
                tasks.push(task);
            }
        }
    }
    let inputs = value
        .get("inputs")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| parse_input(item, source))
                .collect()
        })
        .unwrap_or_default();
    Ok(TaskWorkspace { tasks, inputs })
}

/// Load tasks and inputs from `.vscode/tasks.json` then
/// `.bucode/tasks.json` (`.bucode` entries override by label/id).
pub fn load_task_workspace(root: &Path) -> Result<TaskWorkspace, String> {
    let candidates = [
        root.join(".vscode").join("tasks.json"),
        root.join(".bucode").join("tasks.json"),
    ];
    let mut workspace = TaskWorkspace::default();
    for path in candidates {
        let Ok(text) = super::read_text_file_limited(&path, super::MAX_WORKSPACE_TEXT_BYTES)
        else {
            continue;
        };
        let parsed = parse_tasks_workspace(&text, Some(&path))
            .map_err(|error| format!("{}: {error}", path.display()))?;
        for task in parsed.tasks {
            if let Some(existing) = workspace
                .tasks
                .iter_mut()
                .find(|item| item.label == task.label)
            {
                *existing = task;
            } else {
                workspace.tasks.push(task);
            }
        }
        for input in parsed.inputs {
            if let Some(existing) = workspace.inputs.iter_mut().find(|item| item.id == input.id) {
                *existing = input;
            } else {
                workspace.inputs.push(input);
            }
        }
    }
    Ok(workspace)
}

/// Load tasks from `.vscode/tasks.json` then `.bucode/tasks.json`
/// (`.bucode` entries override by label).
pub fn load_task_definitions(root: &Path) -> Result<Vec<TaskDefinition>, String> {
    Ok(load_task_workspace(root)?.tasks)
}

/// Find a task by label for `preLaunchTask` execution.
pub fn load_task_by_label(
    root: &Path,
    label: &str,
) -> Result<Option<TaskDefinition>, String> {
    Ok(load_task_definitions(root)?
        .into_iter()
        .find(|task| task.label == label))
}

/// A task dependency plan preserving `dependsOrder` semantics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskPlan {
    Task(TaskDefinition),
    Sequence(Vec<TaskPlan>),
    Parallel(Vec<TaskPlan>),
}

impl TaskPlan {
    /// Flatten the plan in depth-first declaration order.
    pub fn flatten(&self, out: &mut Vec<TaskDefinition>) {
        match self {
            TaskPlan::Task(task) => out.push(task.clone()),
            TaskPlan::Sequence(children) | TaskPlan::Parallel(children) => {
                for child in children {
                    child.flatten(out);
                }
            }
        }
    }

    pub fn has_parallel(&self) -> bool {
        match self {
            TaskPlan::Task(_) => false,
            TaskPlan::Parallel(children) => {
                children.len() > 1 || children.iter().any(TaskPlan::has_parallel)
            }
            TaskPlan::Sequence(children) => children.iter().any(TaskPlan::has_parallel),
        }
    }
}

fn collect_task_labels(plan: &TaskPlan, out: &mut BTreeSet<String>) {
    match plan {
        TaskPlan::Task(task) => {
            out.insert(task.label.clone());
        }
        TaskPlan::Sequence(children) | TaskPlan::Parallel(children) => {
            for child in children {
                collect_task_labels(child, out);
            }
        }
    }
}

fn count_task_labels(plan: &TaskPlan, counts: &mut BTreeMap<String, usize>) {
    match plan {
        TaskPlan::Task(task) => {
            *counts.entry(task.label.clone()).or_insert(0) += 1;
        }
        TaskPlan::Sequence(children) | TaskPlan::Parallel(children) => {
            for child in children {
                count_task_labels(child, counts);
            }
        }
    }
}

fn task_depends_on(
    tasks: &[TaskDefinition],
    from: &str,
    target: &str,
    seen: &mut BTreeSet<String>,
) -> bool {
    let Some(task) = tasks.iter().find(|task| task.label == from) else {
        return false;
    };
    for dep in &task.depends_on {
        if dep == target {
            return true;
        }
        if seen.insert(dep.clone()) && task_depends_on(tasks, dep, target, seen) {
            return true;
        }
    }
    false
}

fn collect_ordered_labels(
    plan: &TaskPlan,
    wanted: &BTreeSet<String>,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<String>,
) {
    match plan {
        TaskPlan::Task(task) => {
            if wanted.contains(&task.label) && !seen.contains(&task.label) {
                seen.insert(task.label.clone());
                out.push(task.label.clone());
            }
        }
        TaskPlan::Sequence(children) | TaskPlan::Parallel(children) => {
            for child in children {
                collect_ordered_labels(child, wanted, seen, out);
            }
        }
    }
}

/// Order shared prerequisite roots by first appearance in the branches so
/// hoisting keeps declaration order and each root's own `dependsOrder` shape.
fn shared_task_order(
    tasks: &[TaskDefinition],
    shared: &BTreeSet<String>,
    branches: &[TaskPlan],
) -> Vec<String> {
    let mut roots: BTreeSet<String> = BTreeSet::new();
    for label in shared {
        let has_shared_parent = shared.iter().any(|other| {
            other != label && task_depends_on(tasks, other, label, &mut BTreeSet::new())
        });
        if !has_shared_parent {
            roots.insert(label.clone());
        }
    }
    let mut order = Vec::new();
    let mut seen = BTreeSet::new();
    for branch in branches {
        collect_ordered_labels(branch, &roots, &mut seen, &mut order);
    }
    order
}

/// Remove every task occurrence whose label is in `shared`. Returns the pruned
/// plan and whether anything was removed.
fn remove_shared_tasks(plan: TaskPlan, shared: &BTreeSet<String>) -> (Option<TaskPlan>, bool) {
    match plan {
        TaskPlan::Task(task) => {
            if shared.contains(&task.label) {
                (None, true)
            } else {
                (Some(TaskPlan::Task(task)), false)
            }
        }
        TaskPlan::Sequence(children) => {
            let mut removed = false;
            let mut kept = Vec::with_capacity(children.len());
            for child in children {
                let (plan, child_removed) = remove_shared_tasks(child, shared);
                removed |= child_removed;
                if let Some(plan) = plan {
                    kept.push(plan);
                }
            }
            if !removed {
                return (Some(TaskPlan::Sequence(kept)), false);
            }
            match kept.len() {
                0 => (None, true),
                1 => (kept.pop(), true),
                _ => (Some(TaskPlan::Sequence(kept)), true),
            }
        }
        TaskPlan::Parallel(children) => {
            let mut removed = false;
            let mut kept = Vec::with_capacity(children.len());
            for child in children {
                let (plan, child_removed) = remove_shared_tasks(child, shared);
                removed |= child_removed;
                if let Some(plan) = plan {
                    kept.push(plan);
                }
            }
            if !removed {
                return (Some(TaskPlan::Parallel(kept)), false);
            }
            match kept.len() {
                0 => (None, true),
                1 => (kept.pop(), true),
                _ => (Some(TaskPlan::Parallel(kept)), true),
            }
        }
    }
}

/// Resolve a task and its `dependsOn` chain into a tree that preserves
/// `dependsOrder: "sequence"` barriers and `"parallel"` fan-out. Compound tasks
/// without commands are omitted (only their dependency plan remains), repeated
/// dependencies run once, and cycles/unknown dependencies are rejected. Returns
/// `Ok(None)` when the requested root task is absent.
const MAX_TASK_PLAN_TASKS: usize = 1024;

struct TaskPlanResolver<'a> {
    tasks: &'a [TaskDefinition],
    by_label: BTreeMap<&'a str, &'a TaskDefinition>,
    /// Fully resolved plans independent of the caller's completed-task set.
    /// Memoizing them avoids re-expanding shared subgraphs once per parallel
    /// branch (which is exponential for diamond dependency chains).
    cache: BTreeMap<String, Option<TaskPlan>>,
    resolving: Vec<String>,
    visits: usize,
}

impl<'a> TaskPlanResolver<'a> {
    fn expand(
        &mut self,
        label: &str,
        done: &mut BTreeSet<String>,
    ) -> Result<Option<TaskPlan>, String> {
        if done.contains(label) {
            return Ok(None);
        }
        if let Some(pos) = self.resolving.iter().position(|item| item == label) {
            let mut chain = self.resolving[pos..].to_vec();
            chain.push(label.to_string());
            return Err(format!("task dependency cycle: {}", chain.join(" -> ")));
        }
        let plan = if let Some(cached) = self.cache.get(label) {
            cached.clone()
        } else {
            if self.visits >= MAX_TASK_PLAN_TASKS {
                return Err(format!(
                    "task dependency graph exceeds {MAX_TASK_PLAN_TASKS} tasks"
                ));
            }
            self.visits += 1;
            let task = *self
                .by_label
                .get(label)
                .ok_or_else(|| format!("task '{label}' not found"))?;
            self.resolving.push(label.to_string());
            let mut full_done = BTreeSet::new();
            let dependencies = self.resolve_dependencies(task, &mut full_done)?;
            self.resolving.pop();
            let plan = if task.is_compound() {
                dependencies
            } else {
                let own = TaskPlan::Task(task.clone());
                Some(match dependencies {
                    Some(deps) => TaskPlan::Sequence(vec![deps, own]),
                    None => own,
                })
            };
            self.cache.insert(label.to_string(), plan.clone());
            plan
        };
        let pruned = plan.and_then(|plan| remove_shared_tasks(plan, done).0);
        if let Some(plan) = &pruned {
            collect_task_labels(plan, done);
        }
        done.insert(label.to_string());
        Ok(pruned)
    }

    fn resolve_dependencies(
        &mut self,
        task: &TaskDefinition,
        done: &mut BTreeSet<String>,
    ) -> Result<Option<TaskPlan>, String> {
        if task.depends_on.is_empty() {
            return Ok(None);
        }
        for dep in &task.depends_on {
            if !self.by_label.contains_key(dep.as_str()) {
                return Err(format!(
                    "task '{}' depends on unknown task '{dep}'",
                    task.label
                ));
            }
        }
        if task.depends_order == "sequence" {
            let mut children = Vec::new();
            for dep in &task.depends_on {
                if let Some(child) = self.expand(dep, done)? {
                    children.push(child);
                }
            }
            return Ok(if children.is_empty() {
                None
            } else {
                Some(TaskPlan::Sequence(children))
            });
        }
        // Resolve each parallel branch against the same completed set so
        // shared prerequisites are not silently missing from later
        // branches, then hoist shared tasks to run once up front.
        let mut branch_plans = Vec::new();
        for dep in &task.depends_on {
            let mut branch_done = done.clone();
            if let Some(child) = self.expand(dep, &mut branch_done)? {
                branch_plans.push(child);
            }
        }
        if branch_plans.is_empty() {
            return Ok(None);
        }
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for plan in &branch_plans {
            count_task_labels(plan, &mut counts);
        }
        let shared: BTreeSet<String> = counts
            .into_iter()
            .filter_map(|(label, count)| (count > 1).then_some(label))
            .collect();
        let dependencies = if shared.is_empty() {
            TaskPlan::Parallel(branch_plans)
        } else {
            let order = shared_task_order(self.tasks, &shared, &branch_plans);
            let mut hoisted = Vec::new();
            let mut hoist_done = done.clone();
            for shared_label in order {
                if hoist_done.contains(&shared_label) {
                    continue;
                }
                if let Some(plan) = self.expand(&shared_label, &mut hoist_done)? {
                    hoisted.push(plan);
                }
            }
            let mut remaining = Vec::new();
            for plan in branch_plans {
                let (kept, _) = remove_shared_tasks(plan, &shared);
                if let Some(plan) = kept {
                    remaining.push(plan);
                }
            }
            let hoisted_plan = if hoisted.len() == 1 {
                hoisted.pop().unwrap()
            } else {
                TaskPlan::Sequence(hoisted)
            };
            if remaining.is_empty() {
                hoisted_plan
            } else {
                TaskPlan::Sequence(vec![hoisted_plan, TaskPlan::Parallel(remaining)])
            }
        };
        collect_task_labels(&dependencies, done);
        Ok(Some(dependencies))
    }
}

pub fn resolve_task_plan_tree(
    root: &Path,
    label: &str,
) -> Result<Option<TaskPlan>, String> {
    let workspace = load_task_workspace(root)?;
    resolve_task_plan_tree_from_tasks(&workspace.tasks, label)
}

/// Resolve a task plan against already-loaded task definitions.
pub fn resolve_task_plan_tree_from_tasks(
    tasks: &[TaskDefinition],
    label: &str,
) -> Result<Option<TaskPlan>, String> {
    if !tasks.iter().any(|task| task.label == label) {
        return Ok(None);
    }
    let by_label = tasks
        .iter()
        .map(|task| (task.label.as_str(), task))
        .collect();
    let mut resolver = TaskPlanResolver {
        tasks,
        by_label,
        cache: BTreeMap::new(),
        resolving: Vec::new(),
        visits: 0,
    };
    let mut done = BTreeSet::new();
    Ok(Some(
        resolver
            .expand(label, &mut done)?
            .unwrap_or(TaskPlan::Sequence(Vec::new())),
    ))
}

/// Resolve a task and its `dependsOn` chain into a flat, runnable sequence.
/// Dependencies are emitted before the task that depends on them (post-order),
/// compound tasks without their own command are skipped, and repeated
/// dependencies run once. Returns `Ok(None)` when the requested root task is
/// absent so callers can fall back to extension-provided tasks.
pub fn resolve_task_plan(
    root: &Path,
    label: &str,
) -> Result<Option<Vec<TaskDefinition>>, String> {
    Ok(resolve_task_plan_tree(root, label)?.map(|plan| {
        let mut out = Vec::new();
        plan.flatten(&mut out);
        out
    }))
}

/// Remove common ANSI escape sequences from task output lines.
pub fn strip_ansi(text: &str) -> String {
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
                for seq in chars.by_ref() {
                    if ('@'..='~').contains(&seq) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(seq) = chars.next() {
                    if seq == '\u{7}' {
                        break;
                    }
                    if seq == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some('(') | Some(')') => {
                chars.next();
                chars.next();
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

fn clear_pattern_captures(partial: &mut PartialProblem, pattern: &ProblemPatternDef) {
    if pattern.file.is_some() {
        partial.file = None;
    }
    if pattern.line.is_some() || pattern.location.is_some() {
        partial.line = None;
    }
    if pattern.column.is_some() || pattern.location.is_some() {
        partial.column = None;
    }
    if pattern.end_line.is_some() || pattern.location.is_some() {
        partial.end_line = None;
    }
    if pattern.end_column.is_some() || pattern.location.is_some() {
        partial.end_column = None;
    }
    if pattern.severity.is_some() {
        partial.severity = None;
    }
    if pattern.message.is_some() {
        partial.message = None;
    }
    if pattern.code_index.is_some() || pattern.code_literal.is_some() {
        partial.code = None;
    }
}

fn expand_matcher_path(
    path: &Path,
    cwd: Option<&Path>,
    workspace_root: Option<&Path>,
) -> PathBuf {
    let text = path.to_string_lossy();
    if !text.contains("${") {
        return path.to_path_buf();
    }
    let root = workspace_root
        .or(cwd)
        .unwrap_or_else(|| Path::new("."));
    let cwd_value = cwd.unwrap_or(root);
    let expanded = text
        .replace("${workspaceFolder}", &root.to_string_lossy())
        .replace("${workspaceRoot}", &root.to_string_lossy())
        .replace("${cwd}", &cwd_value.to_string_lossy());
    PathBuf::from(expanded)
}

fn parse_location_capture(value: &str) -> Option<(usize, usize, Option<usize>, Option<usize>)> {
    let parts: Vec<&str> = value.split(',').collect();
    let first = parts.first()?.trim().parse::<usize>().ok()?;
    let line = first.saturating_sub(1);
    let column = parts
        .get(1)
        .and_then(|part| part.trim().parse::<usize>().ok())
        .map(|value| value.saturating_sub(1))
        .unwrap_or(0);
    if parts.len() > 3 {
        let end_line = parts[2].trim().parse::<usize>().ok()?.saturating_sub(1);
        let end_column = parts[3].trim().parse::<usize>().ok()?.saturating_sub(1);
        Some((line, column, Some(end_line), Some(end_column)))
    } else {
        Some((line, column, None, None))
    }
}

impl CompiledMatcher {
    fn new(def: &ProblemMatcherDef, cwd: Option<&Path>, workspace_root: Option<&Path>) -> Option<Self> {
        if def.pattern.is_empty() {
            return None;
        }
        let mut patterns = Vec::with_capacity(def.pattern.len());
        for pattern in &def.pattern {
            if pattern.regexp.is_empty() {
                return None;
            }
            let regex = Regex::new(&pattern.regexp).ok()?;
            patterns.push(CompiledPattern {
                def: pattern.clone(),
                regex,
            });
        }
        let background = def.background.as_ref().map(|bg| CompiledBackground {
            begins: if bg.begins_pattern.is_empty() {
                None
            } else {
                Regex::new(&bg.begins_pattern).ok()
            },
            ends: if bg.ends_pattern.is_empty() {
                None
            } else {
                Regex::new(&bg.ends_pattern).ok()
            },
            active_on_start: bg.active_on_start,
        });
        let active = background
            .as_ref()
            .map(|bg| bg.active_on_start)
            .unwrap_or(true);
        let name = if def.name.is_empty() {
            "task".to_string()
        } else {
            def.name.clone()
        };
        let owner = if def.owner.is_empty() {
            name.clone()
        } else {
            def.owner.clone()
        };
        let source = def
            .source
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&owner)
            .to_string();
        let raw_base = def
            .file_location
            .base
            .clone()
            .or_else(|| cwd.map(Path::to_path_buf))
            .or_else(|| workspace_root.map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let base = expand_matcher_path(&raw_base, cwd, workspace_root);
        let kind = if def.file_location.kind.is_empty() {
            "relative".to_string()
        } else {
            def.file_location.kind.to_ascii_lowercase()
        };
        let mut search_include: Vec<PathBuf> = def
            .file_location
            .include
            .iter()
            .map(|path| expand_matcher_path(path, cwd, workspace_root))
            .collect();
        if kind == "search" && search_include.is_empty() {
            search_include.push(
                workspace_root
                    .or(cwd)
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from(".")),
            );
        }
        let search_exclude: Vec<PathBuf> = def
            .file_location
            .exclude
            .iter()
            .map(|path| expand_matcher_path(path, cwd, workspace_root))
            .collect();
        let default_severity = def
            .severity
            .as_deref()
            .and_then(severity_from_str)
            .unwrap_or(1);
        Some(Self {
            owner,
            source,
            file_kind: kind,
            file_base: base,
            search_include,
            search_exclude,
            search_cache: HashMap::new(),
            apply_to: ProblemApplyTo::from_str(&def.apply_to),
            patterns,
            background,
            active,
            stage: 0,
            partial: PartialProblem::default(),
            default_severity,
        })
    }

    fn resolve_path(&mut self, raw: &str) -> PathBuf {
        if self.file_kind == "search" {
            if let Some(cached) = self.search_cache.get(raw) {
                return cached
                    .clone()
                    .unwrap_or_else(|| PathBuf::from(raw));
            }
            let found =
                search_file_location(raw, &self.search_include, &self.search_exclude);
            if self.search_cache.len() >= 128 {
                self.search_cache.clear();
            }
            self.search_cache
                .insert(raw.to_string(), found.clone());
            return found.unwrap_or_else(|| PathBuf::from(raw));
        }
        let path = Path::new(raw);
        match self.file_kind.as_str() {
            "absolute" => path.to_path_buf(),
            "autodetect" => {
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    self.file_base.join(path)
                }
            }
            _ => self.file_base.join(path),
        }
    }

    fn finish_problem(&mut self) -> Option<TaskProblem> {
        let partial = std::mem::take(&mut self.partial);
        let file = partial.file?;
        let message = partial.message?;
        if message.trim().is_empty() {
            return None;
        }
        Some(TaskProblem {
            path: self.resolve_path(&file),
            line: partial.line.unwrap_or(0),
            column: partial.column.unwrap_or(0),
            end_line: partial.end_line,
            end_column: partial.end_column,
            severity: partial.severity.unwrap_or(self.default_severity),
            message: message.trim().to_string(),
            source: self.source.clone(),
            code: partial.code,
            owner: self.owner.clone(),
            apply_to: self.apply_to,
        })
    }

    fn apply_captures(&mut self, pattern: &ProblemPatternDef, caps: &fancy_regex::Captures<'_>) {
        let capture = |index: Option<usize>| -> Option<String> {
            let index = index?;
            caps.get(index)
                .map(|m| m.as_str().to_string())
                .filter(|s| !s.is_empty())
        };
        if let Some(file) = capture(pattern.file) {
            self.partial.file = Some(file);
        }
        if let Some(location) =
            capture(pattern.location).and_then(|s| parse_location_capture(&s))
        {
            let (line, column, end_line, end_column) = location;
            self.partial.line = Some(line);
            self.partial.column = Some(column);
            if let Some(end_line) = end_line {
                self.partial.end_line = Some(end_line);
            }
            if let Some(end_column) = end_column {
                self.partial.end_column = Some(end_column);
            }
        }
        if let Some(line) = capture(pattern.line).and_then(|s| s.trim().parse::<usize>().ok()) {
            self.partial.line = Some(line.saturating_sub(1));
        }
        if let Some(column) =
            capture(pattern.column).and_then(|s| s.trim().parse::<usize>().ok())
        {
            self.partial.column = Some(column.saturating_sub(1));
        }
        if let Some(end_line) =
            capture(pattern.end_line).and_then(|s| s.trim().parse::<usize>().ok())
        {
            self.partial.end_line = Some(end_line.saturating_sub(1));
        }
        if let Some(end_column) =
            capture(pattern.end_column).and_then(|s| s.trim().parse::<usize>().ok())
        {
            self.partial.end_column = Some(end_column.saturating_sub(1));
        }
        if let Some(severity) = capture(pattern.severity).and_then(|s| severity_from_str(&s)) {
            self.partial.severity = Some(severity);
        }
        if let Some(message) = capture(pattern.message) {
            self.partial.message = Some(message);
        }
        if let Some(code) = capture(pattern.code_index) {
            self.partial.code = Some(code);
        } else if let Some(code) = &pattern.code_literal {
            self.partial.code = Some(code.clone());
        }
    }

    fn feed_line(&mut self, line: &str) -> Option<TaskProblem> {
        let raw = strip_ansi(line);
        if let Some(background) = &self.background {
            if background
                .begins
                .as_ref()
                .is_some_and(|re| re.is_match(&raw).unwrap_or(false))
            {
                self.active = true;
                self.stage = 0;
                self.partial = PartialProblem::default();
            }
        }
        let mut found = None;
        if self.active {
            loop {
                let Some(pattern) = self.patterns.get(self.stage) else {
                    self.stage = 0;
                    self.partial = PartialProblem::default();
                    break;
                };
                let caps = match pattern.regex.captures(&raw) {
                    Ok(Some(caps)) => caps,
                    _ => {
                        if self.stage > 0 {
                            self.stage = 0;
                            self.partial = PartialProblem::default();
                            continue;
                        }
                        break;
                    }
                };
                let def = pattern.def.clone();
                self.apply_captures(&def, &caps);
                self.stage += 1;
                if self.stage >= self.patterns.len() {
                    let looping = self
                        .patterns
                        .last()
                        .is_some_and(|pattern| pattern.def.loop_pattern);
                    let kept = looping.then(|| self.partial.clone());
                    found = self.finish_problem();
                    self.stage = 0;
                    self.partial = PartialProblem::default();
                    if let (Some(mut kept), Some(last)) =
                        (kept, self.patterns.last())
                    {
                        clear_pattern_captures(&mut kept, &last.def);
                        self.stage = self.patterns.len().saturating_sub(1);
                        self.partial = kept;
                    }
                }
                break;
            }
        }
        if let Some(background) = &self.background {
            if background
                .ends
                .as_ref()
                .is_some_and(|re| re.is_match(&raw).unwrap_or(false))
            {
                self.active = false;
                self.stage = 0;
                self.partial = PartialProblem::default();
            }
        }
        if found.is_none() {
            return None;
        }
        found
    }
}

/// Line-buffered problem matcher runtime for one task execution.
pub struct TaskProblemMatcherSet {
    matchers: Vec<CompiledMatcher>,
    pending: Vec<u8>,
}

impl TaskProblemMatcherSet {
    pub fn new(
        defs: &[ProblemMatcherDef],
        cwd: Option<&Path>,
        workspace_root: Option<&Path>,
    ) -> Self {
        let matchers = defs
            .iter()
            .filter_map(|def| CompiledMatcher::new(def, cwd, workspace_root))
            .collect();
        Self {
            matchers,
            pending: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.matchers.is_empty()
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) -> Vec<TaskProblem> {
        if self.matchers.is_empty() {
            return Vec::new();
        }
        // Keep raw bytes until a complete line arrives so UTF-8 characters
        // split across reads are decoded intact rather than corrupted into
        // replacement characters.
        self.pending.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut consumed = 0;
        while let Some(rel) = memchr::memchr(b'\n', &self.pending[consumed..]) {
            let end = consumed + rel;
            let line = String::from_utf8_lossy(&self.pending[consumed..end]);
            let line = line.trim_end_matches('\r');
            for matcher in &mut self.matchers {
                if let Some(problem) = matcher.feed_line(line) {
                    out.push(problem);
                }
            }
            consumed = end + 1;
        }
        if consumed > 0 {
            self.pending.drain(..consumed);
        }
        if self.pending.len() > 1_048_576 {
            let drain = self.pending.len() - 65_536;
            self.pending.drain(..drain);
            // Do not start the retained tail in the middle of a multi-byte
            // character; raw bytes make this safe either way, but skipping
            // continuation bytes avoids a leading replacement character.
            let skip = self
                .pending
                .iter()
                .position(|&b| b & 0b1100_0000 != 0b1000_0000)
                .unwrap_or(self.pending.len());
            self.pending.drain(..skip);
        }
        out
    }

    pub fn finish(&mut self) -> Vec<TaskProblem> {
        if self.matchers.is_empty() || self.pending.is_empty() {
            return Vec::new();
        }
        let line_bytes = std::mem::take(&mut self.pending);
        let line = String::from_utf8_lossy(&line_bytes);
        let line = line.trim_end_matches('\r');
        let mut out = Vec::new();
        for matcher in &mut self.matchers {
            if let Some(problem) = matcher.feed_line(line) {
                out.push(problem);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn matcher(value: serde_json::Value) -> ProblemMatcherDef {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn matches_single_line_problem_and_strips_ansi() {
        let def = matcher(json!({
            "name": "demo",
            "owner": "demo",
            "source": "Demo",
            "fileLocation": {"kind": "relative", "base": "/work"},
            "pattern": [{
                "regexp": "^([^:]+):(\\d+):(\\d+): (error|warning): (.*)$",
                "file": 1,
                "line": 2,
                "column": 3,
                "severity": 4,
                "message": 5,
                "codeLiteral": "D1"
            }]
        }));
        let mut set = TaskProblemMatcherSet::new(&[def], None, None);
        let problems = set.feed_bytes(b"\x1b[31mfile.rs:4:7: warning: bad thing\x1b[0m\r\n");
        assert_eq!(problems.len(), 1);
        let problem = &problems[0];
        assert_eq!(problem.path, PathBuf::from("/work/file.rs"));
        assert_eq!(problem.line, 3);
        assert_eq!(problem.column, 6);
        assert_eq!(problem.severity, 2);
        assert_eq!(problem.message, "bad thing");
        assert_eq!(problem.source, "Demo");
        assert_eq!(problem.code.as_deref(), Some("D1"));
    }

    #[test]
    fn matches_multiline_patterns_and_background_window() {
        let def = matcher(json!({
            "name": "bg",
            "owner": "bg",
            "fileLocation": {"kind": "absolute"},
            "background": {
                "beginsPattern": "^BEGIN",
                "endsPattern": "^END",
                "activeOnStart": false
            },
            "pattern": [
                {"regexp": "^File \"([^\"]+)\", line (\\d+)", "file": 1, "line": 2},
                {"regexp": "^\\s*(.*Error.*)$", "message": 1}
            ]
        }));
        let mut set = TaskProblemMatcherSet::new(&[def], None, None);
        let ignored = set.feed_bytes(b"/tmp/a.rs:1:1: error\n");
        assert!(ignored.is_empty());
        let out = set.feed_bytes(
            b"BEGIN\nFile \"/tmp/a.rs\", line 9\n  ValueError: bad\nEND\nFile \"/tmp/b.rs\", line 2\n  Error: ignored\n",
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].path, PathBuf::from("/tmp/a.rs"));
        assert_eq!(out[0].line, 8);
        assert_eq!(out[0].message, "ValueError: bad");
        assert_eq!(out[0].severity, 1);
    }

    #[test]
    fn parses_named_tasks_json() {
        let dir = std::env::temp_dir().join(format!("bucode-tasks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::write(
            dir.join(".vscode/tasks.json"),
            r#"{
                // comment
                "version": "2.0.0",
                "tasks": [
                    {
                        "label": "Build",
                        "type": "shell",
                        "command": "make",
                        "args": ["all"],
                        "isBackground": true,
                        "options": { "cwd": "${workspaceFolder}", "env": { "MODE": "test" } }
                    },
                    {
                        "label": "Run",
                        "type": "process",
                        "command": "/bin/echo",
                        "args": ["hi"],
                        "options": { "shell": { "executable": "/bin/sh", "args": ["-c"] } }
                    },
                    {
                        "label": "Compile",
                        "type": "shell",
                        "command": "make",
                        "dependsOn": "Build",
                        "dependsOrder": "sequence"
                    },
                    {
                        "label": "All",
                        "dependsOn": ["Compile", { "label": "Run" }]
                    }
                ]
            }"#,
        )
        .unwrap();
        let build = load_task_by_label(&dir, "Build").unwrap().unwrap();
        assert_eq!(build.kind, "shell");
        assert_eq!(build.command.as_deref(), Some("make"));
        assert_eq!(build.args, vec!["all"]);
        assert!(build.is_background);
        assert_eq!(build.cwd.as_deref(), Some(Path::new("${workspaceFolder}")));
        assert_eq!(build.env.get("MODE").map(String::as_str), Some("test"));
        let run = load_task_by_label(&dir, "Run").unwrap().unwrap();
        assert_eq!(run.kind, "process");
        assert_eq!(run.shell_path.as_deref(), Some("/bin/sh"));
        assert_eq!(run.shell_args, vec!["-c"]);
        let compile = load_task_by_label(&dir, "Compile").unwrap().unwrap();
        assert_eq!(compile.depends_on, vec!["Build"]);
        assert_eq!(compile.depends_order, "sequence");
        let all = load_task_by_label(&dir, "All").unwrap().unwrap();
        assert_eq!(all.depends_on, vec!["Compile", "Run"]);
        assert!(all.is_compound());
        assert_eq!(all.depends_order, "parallel");
        assert!(load_task_by_label(&dir, "Missing").unwrap().is_none());

        // Plan flattening: nested dependencies, dedupe, compound skip.
        let plan = resolve_task_plan(&dir, "All").unwrap().unwrap();
        let labels: Vec<&str> = plan.iter().map(|task| task.label.as_str()).collect();
        assert_eq!(labels, vec!["Build", "Compile", "Run"]);
        assert!(resolve_task_plan(&dir, "Missing").unwrap().is_none());

        // Plan tree preserves parallel vs sequence ordering.
        let tree = resolve_task_plan_tree(&dir, "All").unwrap().unwrap();
        assert!(tree.has_parallel());
        match &tree {
            TaskPlan::Parallel(children) => {
                assert_eq!(children.len(), 2);
                assert!(matches!(&children[0], TaskPlan::Sequence(_)));
            }
            other => panic!("expected parallel root, got {other:?}"),
        }
        let sequence_dir = std::env::temp_dir().join(format!(
            "bucode-task-tree-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&sequence_dir);
        std::fs::create_dir_all(sequence_dir.join(".vscode")).unwrap();
        std::fs::write(
            sequence_dir.join(".vscode/tasks.json"),
            r#"{"tasks":[
                {"label":"A","type":"shell","command":"true"},
                {"label":"B","type":"shell","command":"true"},
                {"label":"Seq","type":"shell","command":"true","dependsOn":["A","B"],"dependsOrder":"sequence"}
            ]}"#,
        )
        .unwrap();
        let seq_tree = resolve_task_plan_tree(&sequence_dir, "Seq")
            .unwrap()
            .unwrap();
        assert!(!seq_tree.has_parallel());
        match &seq_tree {
            TaskPlan::Sequence(children) => {
                assert!(matches!(&children[0], TaskPlan::Sequence(_)));
                assert!(matches!(&children[1], TaskPlan::Task(task) if task.label == "Seq"));
            }
            other => panic!("expected sequence root, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&sequence_dir);

        // Unknown dependency and cycles are rejected.
        std::fs::write(
            dir.join(".vscode/tasks.json"),
            r#"{"tasks":[
                {"label":"A","dependsOn":["B"]},
                {"label":"B","dependsOn":["A"]}
            ]}"#,
        )
        .unwrap();
        let err = resolve_task_plan(&dir, "A").unwrap_err();
        assert!(err.contains("cycle"), "{err}");
        std::fs::write(
            dir.join(".vscode/tasks.json"),
            r#"{"tasks":[{"label":"A","dependsOn":["Nope"]}]}"#,
        )
        .unwrap();
        let err = resolve_task_plan(&dir, "A").unwrap_err();
        assert!(err.contains("unknown task 'Nope'"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_task_inputs_and_references_with_workspace_overrides() {
        let text = r#"{
            "version": "2.0.0",
            "inputs": [
                {
                    "id": "target",
                    "type": "pickString",
                    "description": "Build target",
                    "options": ["debug", { "label": "Release", "value": "release" }],
                    "default": "debug"
                },
                { "id": "out", "type": "promptString", "password": true }
            ],
            "tasks": [{
                "label": "Build",
                "type": "shell",
                "command": "cargo",
                "args": ["build", "--profile", "${input:target}", "${input:target}"],
                "options": {
                    "cwd": "${workspaceFolder}/${input:out}",
                    "env": { "OUT": "${input: out}" }
                }
            }]
        }"#;
        let workspace = parse_tasks_workspace(text, None).unwrap();
        assert_eq!(workspace.tasks.len(), 1);
        assert_eq!(workspace.inputs.len(), 2);
        assert_eq!(workspace.inputs[0].kind, "pickString");
        assert_eq!(workspace.inputs[0].options[1].value, "release");
        assert!(workspace.inputs[1].password);
        assert_eq!(
            task_input_refs(&workspace.tasks[0]),
            vec!["target".to_string(), "out".to_string()]
        );

        let dir = std::env::temp_dir().join(format!(
            "bucode-task-inputs-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::create_dir_all(dir.join(".bucode")).unwrap();
        std::fs::write(
            dir.join(".vscode/tasks.json"),
            r#"{
                "inputs": [
                    { "id": "target", "type": "promptString", "default": "debug" },
                    { "id": "unused", "type": "promptString" }
                ],
                "tasks": [{ "label": "Build", "command": "old" }]
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".bucode/tasks.json"),
            r#"{
                "inputs": [
                    { "id": "target", "type": "pickString", "options": ["release"] }
                ],
                "tasks": [{
                    "label": "Build",
                    "command": "build",
                    "args": ["${input:target}"]
                }]
            }"#,
        )
        .unwrap();
        let loaded = load_task_workspace(&dir).unwrap();
        assert_eq!(loaded.tasks.len(), 1);
        assert_eq!(loaded.tasks[0].command.as_deref(), Some("build"));
        assert_eq!(loaded.inputs.len(), 2);
        let target = loaded
            .inputs
            .iter()
            .find(|input| input.id == "target")
            .unwrap();
        assert_eq!(target.kind, "pickString");
        assert_eq!(target.options[0].value, "release");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn platform_overrides_replace_command_args_and_merge_options() {
        let text = r#"{
            "version": "2.0.0",
            "tasks": [
                {
                    "label": "Build",
                    "type": "shell",
                    "command": "base",
                    "args": ["base-arg"],
                    "options": {
                        "cwd": "base-dir",
                        "env": { "KEEP": "1", "MODE": "base" },
                        "shell": { "executable": "/bin/sh", "args": ["-c"] }
                    },
                    "windows": {
                        "type": "process",
                        "command": "cmd.exe",
                        "args": ["/C", "build"],
                        "options": {
                            "cwd": "win-dir",
                            "env": { "MODE": "windows", "EXTRA": 2 },
                            "shell": { "executable": "cmd.exe" }
                        }
                    },
                    "osx": {
                        "command": "/bin/zsh",
                        "args": ["mac"],
                        "options": { "env": { "MODE": "mac" } }
                    },
                    "linux": {
                        "command": "bash",
                        "args": ["-e", "make"],
                        "options": {
                            "cwd": "linux-dir",
                            "env": { "MODE": "linux" },
                            "shell": { "args": ["-lc"] }
                        }
                    }
                },
                {
                    "label": "Run",
                    "type": "process",
                    "command": "base-run"
                }
            ],
            "windows": { "tasks": [{ "label": "Legacy", "command": "win-legacy" }] },
            "osx": { "tasks": [{ "label": "Legacy", "command": "mac-legacy" }] },
            "linux": {
                "tasks": [
                    { "label": "Legacy", "command": "linux-legacy" },
                    { "label": "Run", "command": "linux-run" }
                ]
            }
        }"#;

        let windows = parse_tasks_json_for_platform(text, TaskPlatform::Windows).unwrap();
        let build = windows.iter().find(|task| task.label == "Build").unwrap();
        assert_eq!(build.kind, "process");
        assert_eq!(build.command.as_deref(), Some("cmd.exe"));
        assert_eq!(build.args, vec!["/C", "build"]);
        assert_eq!(build.cwd.as_deref(), Some(Path::new("win-dir")));
        assert_eq!(build.env.get("KEEP").map(String::as_str), Some("1"));
        assert_eq!(build.env.get("MODE").map(String::as_str), Some("windows"));
        assert_eq!(build.env.get("EXTRA").map(String::as_str), Some("2"));
        assert_eq!(build.shell_path.as_deref(), Some("cmd.exe"));
        assert_eq!(build.shell_args, vec!["-c"]);
        assert!(
            windows
                .iter()
                .any(|task| task.label == "Legacy"
                    && task.command.as_deref() == Some("win-legacy"))
        );
        assert!(
            windows
                .iter()
                .any(|task| task.label == "Run"
                    && task.command.as_deref() == Some("base-run"))
        );

        let mac = parse_tasks_json_for_platform(text, TaskPlatform::MacOs).unwrap();
        let build = mac.iter().find(|task| task.label == "Build").unwrap();
        assert_eq!(build.kind, "shell");
        assert_eq!(build.command.as_deref(), Some("/bin/zsh"));
        assert_eq!(build.args, vec!["mac"]);
        assert_eq!(build.cwd.as_deref(), Some(Path::new("base-dir")));
        assert_eq!(build.env.get("KEEP").map(String::as_str), Some("1"));
        assert_eq!(build.env.get("MODE").map(String::as_str), Some("mac"));
        assert_eq!(build.shell_path.as_deref(), Some("/bin/sh"));
        assert_eq!(build.shell_args, vec!["-c"]);
        assert!(
            mac.iter()
                .any(|task| task.label == "Legacy"
                    && task.command.as_deref() == Some("mac-legacy"))
        );

        let linux = parse_tasks_json_for_platform(text, TaskPlatform::Linux).unwrap();
        let build = linux.iter().find(|task| task.label == "Build").unwrap();
        assert_eq!(build.command.as_deref(), Some("bash"));
        assert_eq!(build.args, vec!["-e", "make"]);
        assert_eq!(build.cwd.as_deref(), Some(Path::new("linux-dir")));
        assert_eq!(build.env.get("KEEP").map(String::as_str), Some("1"));
        assert_eq!(build.env.get("MODE").map(String::as_str), Some("linux"));
        assert_eq!(build.shell_path.as_deref(), Some("/bin/sh"));
        assert_eq!(build.shell_args, vec!["-lc"]);
        let legacy = linux.iter().find(|task| task.label == "Legacy").unwrap();
        assert_eq!(legacy.command.as_deref(), Some("linux-legacy"));
        let run = linux.iter().find(|task| task.label == "Run").unwrap();
        assert_eq!(run.kind, "shell");
        assert_eq!(run.command.as_deref(), Some("linux-run"));

        assert_eq!(
            parse_tasks_json(text).unwrap(),
            parse_tasks_json_for_platform(text, TaskPlatform::current()).unwrap()
        );
    }

    #[test]
    fn buffers_partial_lines_until_newline() {
        let def = matcher(json!({
            "name": "demo",
            "pattern": [{
                "regexp": "^(.+):(\\d+): (.*)$",
                "file": 1,
                "line": 2,
                "message": 3
            }]
        }));
        let mut set = TaskProblemMatcherSet::new(&[def], Some(Path::new("/tmp")), None);
        assert!(set.feed_bytes(b"a.rs:1: hi").is_empty());
        let out = set.feed_bytes(b" there\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].message, "hi there");
    }

    #[test]
    fn loop_pattern_repeats_last_line_and_captures_end_positions() {
        let def = matcher(json!({
            "name": "loop",
            "fileLocation": {"kind": "absolute"},
            "pattern": [
                {"regexp": "^File (.*)$", "file": 1},
                {
                    "regexp": "^Line (\\d+): (\\d+)-(\\d+):(\\d+), (.*)$",
                    "line": 1,
                    "column": 2,
                    "endLine": 3,
                    "endColumn": 4,
                    "message": 5,
                    "loop": true
                }
            ]
        }));
        let mut set = TaskProblemMatcherSet::new(&[def], None, None);
        let out = set.feed_bytes(
            b"File /tmp/a.rs\nLine 1: 2-3:4, one\nLine 5: 6-7:8, two\nFile /tmp/b.rs\nLine 9: 10-11:12, three\n",
        );
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].path, PathBuf::from("/tmp/a.rs"));
        assert_eq!(out[0].line, 0);
        assert_eq!(out[0].column, 1);
        assert_eq!(out[0].end_line, Some(2));
        assert_eq!(out[0].end_column, Some(3));
        assert_eq!(out[0].message, "one");
        assert_eq!(out[1].path, PathBuf::from("/tmp/a.rs"));
        assert_eq!(out[1].line, 4);
        assert_eq!(out[1].column, 5);
        assert_eq!(out[1].end_line, Some(6));
        assert_eq!(out[1].end_column, Some(7));
        assert_eq!(out[1].message, "two");
        assert_eq!(out[2].path, PathBuf::from("/tmp/b.rs"));
        assert_eq!(out[2].line, 8);
        assert_eq!(out[2].message, "three");
    }

    #[test]
    fn hidden_tasks_are_retained_for_dependencies() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-task-hidden-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::write(
            dir.join(".vscode/tasks.json"),
            r#"{"tasks":[
                {"label":"Hidden","type":"shell","command":"echo hi","hidden":true},
                {"label":"Visible","type":"shell","command":"echo hi"},
                {"label":"All","dependsOn":["Hidden"]}
            ]}"#,
        )
        .unwrap();
        let hidden = load_task_by_label(&dir, "Hidden").unwrap().unwrap();
        assert!(hidden.hidden);
        let visible = load_task_by_label(&dir, "Visible").unwrap().unwrap();
        assert!(!visible.hidden);
        let plan = resolve_task_plan(&dir, "All").unwrap().unwrap();
        let labels: Vec<&str> = plan.iter().map(|task| task.label.as_str()).collect();
        assert_eq!(labels, vec!["Hidden"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_branches_share_hoisted_prerequisites_once() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-task-shared-deps-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::write(
            dir.join(".vscode/tasks.json"),
            r#"{"tasks":[
                {"label":"Base","type":"shell","command":"true"},
                {"label":"Shared","type":"shell","command":"true","dependsOn":["Base"],"dependsOrder":"sequence"},
                {"label":"A","type":"shell","command":"true","dependsOn":["Shared"],"dependsOrder":"sequence"},
                {"label":"B","type":"shell","command":"true","dependsOn":["Shared"],"dependsOrder":"sequence"},
                {"label":"All","dependsOn":["A","B"],"dependsOrder":"parallel"}
            ]}"#,
        )
        .unwrap();
        let tree = resolve_task_plan_tree(&dir, "All").unwrap().unwrap();
        assert!(tree.has_parallel(), "A and B should still run in parallel");
        let plan = resolve_task_plan(&dir, "All").unwrap().unwrap();
        let labels: Vec<&str> = plan.iter().map(|task| task.label.as_str()).collect();
        assert_eq!(labels, vec!["Base", "Shared", "A", "B"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_shared_prerequisites_preserve_branch_sequence_order() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-task-shared-order-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::write(
            dir.join(".vscode/tasks.json"),
            r#"{"tasks":[
                {"label":"Zed","type":"shell","command":"true"},
                {"label":"Alpha","type":"shell","command":"true"},
                {"label":"Left","type":"shell","command":"true","dependsOn":["Zed","Alpha"],"dependsOrder":"sequence"},
                {"label":"Right","type":"shell","command":"true","dependsOn":["Zed","Alpha"],"dependsOrder":"sequence"},
                {"label":"All","dependsOn":["Left","Right"],"dependsOrder":"parallel"}
            ]}"#,
        )
        .unwrap();
        let plan = resolve_task_plan(&dir, "All").unwrap().unwrap();
        let labels: Vec<&str> = plan.iter().map(|task| task.label.as_str()).collect();
        assert_eq!(labels, vec!["Zed", "Alpha", "Left", "Right"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_shared_prerequisites_keep_nested_parallel_shape() {
        fn has_parallel_pair(plan: &TaskPlan, left: &str, right: &str) -> bool {
            match plan {
                TaskPlan::Task(_) => false,
                TaskPlan::Sequence(children) => children
                    .iter()
                    .any(|child| has_parallel_pair(child, left, right)),
                TaskPlan::Parallel(children) => {
                    let direct_tasks: Vec<&str> = children
                        .iter()
                        .filter_map(|child| match child {
                            TaskPlan::Task(task) => Some(task.label.as_str()),
                            _ => None,
                        })
                        .collect();
                    (direct_tasks.contains(&left) && direct_tasks.contains(&right))
                        || children
                            .iter()
                            .any(|child| has_parallel_pair(child, left, right))
                }
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "bucode-task-shared-parallel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        std::fs::write(
            dir.join(".vscode/tasks.json"),
            r#"{"tasks":[
                {"label":"Zed","type":"shell","command":"true"},
                {"label":"Alpha","type":"shell","command":"true"},
                {"label":"Shared","type":"shell","command":"true","dependsOn":["Zed","Alpha"],"dependsOrder":"parallel"},
                {"label":"A","type":"shell","command":"true","dependsOn":["Shared"],"dependsOrder":"sequence"},
                {"label":"B","type":"shell","command":"true","dependsOn":["Shared"],"dependsOrder":"sequence"},
                {"label":"All","dependsOn":["A","B"],"dependsOrder":"parallel"}
            ]}"#,
        )
        .unwrap();
        let tree = resolve_task_plan_tree(&dir, "All").unwrap().unwrap();
        assert!(
            has_parallel_pair(&tree, "Zed", "Alpha"),
            "shared parallel prerequisites should stay parallel: {tree:?}"
        );
        let plan = resolve_task_plan(&dir, "All").unwrap().unwrap();
        let labels: Vec<&str> = plan.iter().map(|task| task.label.as_str()).collect();
        assert_eq!(labels, vec!["Zed", "Alpha", "Shared", "A", "B"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn out_of_range_capture_indices_are_ignored() {
        let def = matcher(json!({
            "name": "bounds",
            "pattern": [{
                "regexp": "^(.*)$",
                "file": 999,
                "line": 999,
                "message": 1
            }]
        }));
        let mut set = TaskProblemMatcherSet::new(&[def], None, None);
        assert!(set.feed_bytes(b"hello\n").is_empty());
    }

    #[test]
    fn feeds_split_utf8_and_large_pending_lines_without_corruption_or_panic() {
        let def = matcher(json!({
            "name": "utf8",
            "fileLocation": {"kind": "relative", "base": "/tmp"},
            "pattern": [{
                "regexp": "^([a-z.]+): (.*)$",
                "file": 1,
                "message": 2
            }]
        }));
        let mut set = TaskProblemMatcherSet::new(&[def.clone()], None, None);
        let line = "a.rs: café 😀\n".as_bytes();
        let mut problems = Vec::new();
        for byte in line {
            problems.extend(set.feed_bytes(&[*byte]));
        }
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].path, PathBuf::from("/tmp/a.rs"));
        assert_eq!(problems[0].message, "café 😀");

        let mut finished = TaskProblemMatcherSet::new(&[def.clone()], None, None);
        let bytes = "a.rs: fin é".as_bytes();
        let (head, tail) = bytes.split_at(bytes.len() - 2);
        assert!(finished.feed_bytes(head).is_empty());
        assert!(finished.feed_bytes(tail).is_empty());
        let done = finished.finish();
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].message, "fin é");

        // Overflow truncation used to panic if the drain point fell inside a
        // multi-byte character. An odd total length forces a non-boundary drain.
        let mut overflow = TaskProblemMatcherSet::new(&[def], None, None);
        let mut blob = "é".repeat(550_000).into_bytes();
        blob.push(b'x');
        let _ = overflow.feed_bytes(&blob);
        let _ = overflow.feed_bytes(b"\n");
        let out = overflow.feed_bytes(b"a.rs: after overflow\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].message, "after overflow");
    }

    #[test]
    fn diamond_dependency_dag_resolves_once_per_task() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-task-diamond-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".vscode")).unwrap();
        let levels = 30usize;
        let mut tasks = Vec::new();
        for level in 0..levels {
            for suffix in ["a", "b"] {
                let label = format!("L{level}{suffix}");
                if level + 1 < levels {
                    tasks.push(serde_json::json!({
                        "label": label,
                        "type": "shell",
                        "command": "true",
                        "dependsOn": [
                            format!("L{}a", level + 1),
                            format!("L{}b", level + 1)
                        ],
                        "dependsOrder": "parallel"
                    }));
                } else {
                    tasks.push(serde_json::json!({
                        "label": label,
                        "type": "shell",
                        "command": "true"
                    }));
                }
            }
        }
        tasks.push(serde_json::json!({
            "label": "Root",
            "type": "shell",
            "command": "true",
            "dependsOn": ["L0a", "L0b"],
            "dependsOrder": "parallel"
        }));
        std::fs::write(
            dir.join(".vscode/tasks.json"),
            serde_json::json!({ "tasks": tasks }).to_string(),
        )
        .unwrap();
        let plan = resolve_task_plan(&dir, "Root").unwrap().unwrap();
        let labels: Vec<&str> = plan.iter().map(|task| task.label.as_str()).collect();
        assert_eq!(labels.len(), levels * 2 + 1);
        let unique: BTreeSet<&str> = labels.iter().copied().collect();
        assert_eq!(unique.len(), labels.len());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn local_tasks_json_problem_matchers_and_builtin_catalogs() {
        let text = r#"{
            "version": "2.0.0",
            "tasks": [
                {
                    "label": "Inline",
                    "type": "shell",
                    "command": "true",
                    "problemMatcher": {
                        "owner": "local",
                        "source": "Local",
                        "fileLocation": ["relative", "${workspaceFolder}/src"],
                        "pattern": [{
                            "regexp": "^(.+):(\\d+):(\\d+): (error|warning): (.*)$",
                            "file": 1,
                            "line": 2,
                            "column": 3,
                            "severity": 4,
                            "message": 5
                        }]
                    }
                },
                {
                    "label": "Builtin",
                    "type": "shell",
                    "command": "true",
                    "problemMatcher": "$eslint-compact"
                },
                {
                    "label": "Style",
                    "type": "shell",
                    "command": "true",
                    "problemMatcher": "$eslint-stylish"
                },
                {
                    "label": "Declared",
                    "type": "shell",
                    "command": "true",
                    "problemMatcher": "$myMatcher"
                },
                {
                    "label": "Base",
                    "type": "shell",
                    "command": "true",
                    "problemMatcher": {
                        "base": "$go",
                        "owner": "override",
                        "source": "Go custom"
                    }
                },
                {
                    "label": "Default",
                    "type": "shell",
                    "command": "true"
                },
                {
                    "label": "Platform",
                    "type": "shell",
                    "command": "true",
                    "problemMatcher": "$go",
                    "windows": { "problemMatcher": "$msCompile" },
                    "linux": { "problemMatcher": "$gulp-tsc" }
                }
            ],
            "declares": [{
                "name": "myMatcher",
                "owner": "declared",
                "source": "Decl",
                "fileLocation": "absolute",
                "pattern": {
                    "regexp": "^DECL:(.+):(\\d+):(.*)$",
                    "file": 1,
                    "line": 2,
                    "message": 3
                }
            }],
            "problemMatcher": [{
                "owner": "global",
                "source": "Global",
                "fileLocation": "absolute",
                "pattern": {
                    "regexp": "^GLOB:(.+):(\\d+):(.*)$",
                    "file": 1,
                    "line": 2,
                    "message": 3
                }
            }]
        }"#;

        let tasks = parse_tasks_json(text).unwrap();
        let by_label = |label: &str| tasks.iter().find(|task| task.label == label).unwrap();
        let root = Path::new("/work");

        let inline = &by_label("Inline").problem_matchers;
        assert_eq!(inline.len(), 1);
        assert_eq!(inline[0].owner, "local");
        let mut set = TaskProblemMatcherSet::new(inline, None, Some(root));
        let problems = set.feed_bytes(b"a.rs:4:2: warning: bad local\n");
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].path, PathBuf::from("/work/src/a.rs"));
        assert_eq!(problems[0].line, 3);
        assert_eq!(problems[0].column, 1);
        assert_eq!(problems[0].severity, 2);
        assert_eq!(problems[0].message, "bad local");

        let eslint = &by_label("Builtin").problem_matchers;
        assert_eq!(eslint.len(), 1);
        assert_eq!(eslint[0].owner, "eslint");
        let mut set = TaskProblemMatcherSet::new(eslint, None, Some(root));
        let problems = set.feed_bytes(b"a.js: line 7, col 3, Error - bad thing (no-undef)\n");
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].path, PathBuf::from("a.js"));
        assert_eq!(problems[0].line, 6);
        assert_eq!(problems[0].column, 2);
        assert_eq!(problems[0].severity, 1);
        assert_eq!(problems[0].message, "bad thing");
        assert_eq!(problems[0].code.as_deref(), Some("no-undef"));

        let stylish = &by_label("Style").problem_matchers;
        assert_eq!(stylish.len(), 1);
        let mut set = TaskProblemMatcherSet::new(stylish, None, Some(root));
        let problems = set.feed_bytes(
            b"/tmp/b.js\n  2:4  error  bad style  no-semi\n  5:1  warning  second  unused\n",
        );
        assert_eq!(problems.len(), 2);
        assert_eq!(problems[0].path, PathBuf::from("/tmp/b.js"));
        assert_eq!(problems[0].line, 1);
        assert_eq!(problems[0].column, 3);
        assert_eq!(problems[0].message, "bad style");
        assert_eq!(problems[0].code.as_deref(), Some("no-semi"));
        assert_eq!(problems[1].line, 4);
        assert_eq!(problems[1].severity, 2);
        assert_eq!(problems[1].message, "second");

        let declared = &by_label("Declared").problem_matchers;
        assert_eq!(declared.len(), 1);
        assert_eq!(declared[0].owner, "declared");
        assert_eq!(declared[0].source.as_deref(), Some("Decl"));
        let mut set = TaskProblemMatcherSet::new(declared, None, Some(root));
        let problems = set.feed_bytes(b"DECL:/tmp/c.rs:9:oops\n");
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].path, PathBuf::from("/tmp/c.rs"));
        assert_eq!(problems[0].line, 8);
        assert_eq!(problems[0].message, "oops");

        let base = &by_label("Base").problem_matchers;
        assert_eq!(base.len(), 1);
        assert_eq!(base[0].owner, "override");
        assert_eq!(base[0].source.as_deref(), Some("Go custom"));
        let mut set = TaskProblemMatcherSet::new(base, None, Some(root));
        let problems = set.feed_bytes(b"main.go:10:2: bad go\n");
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].path, PathBuf::from("/work/main.go"));
        assert_eq!(problems[0].line, 9);
        assert_eq!(problems[0].column, 1);
        assert_eq!(problems[0].message, "bad go");
        assert_eq!(problems[0].owner, "override");

        let global = &by_label("Default").problem_matchers;
        assert_eq!(global.len(), 1);
        assert_eq!(global[0].owner, "global");
        let mut set = TaskProblemMatcherSet::new(global, None, Some(root));
        let problems = set.feed_bytes(b"GLOB:x.rs:3:global\n");
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].message, "global");

        // Parse command output location captures with start/end positions.
        let ms = builtin_problem_matcher("msCompile").unwrap();
        let mut set = TaskProblemMatcherSet::new(&[ms], None, Some(root));
        let problems = set.feed_bytes(b"/tmp/m.cpp(12,4): error C2065: undeclared\n");
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].path, PathBuf::from("/tmp/m.cpp"));
        assert_eq!(problems[0].line, 11);
        assert_eq!(problems[0].column, 3);
        assert_eq!(problems[0].severity, 1);
        assert_eq!(problems[0].code.as_deref(), Some("C2065"));
        assert_eq!(problems[0].message, "undeclared");

        // Platform-specific problemMatcher overrides replace the base.
        let windows = parse_tasks_json_for_platform(text, TaskPlatform::Windows).unwrap();
        let platform = windows.iter().find(|task| task.label == "Platform").unwrap();
        assert_eq!(platform.problem_matchers[0].owner, "msCompile");
        let linux = parse_tasks_json_for_platform(text, TaskPlatform::Linux).unwrap();
        let platform = linux.iter().find(|task| task.label == "Platform").unwrap();
        assert_eq!(platform.problem_matchers[0].owner, "typescript");
        let mac = parse_tasks_json_for_platform(text, TaskPlatform::MacOs).unwrap();
        let platform = mac.iter().find(|task| task.label == "Platform").unwrap();
        assert_eq!(platform.problem_matchers[0].owner, "go");
    }

    #[test]
    fn problem_matcher_apply_to_and_search_file_location() {
        let root = std::env::temp_dir().join(format!(
            "bucode-task-search-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        std::fs::write(root.join("src/deep/found.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("vendor/found.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("vendor/only_vendor.rs"), "fn main() {}\n").unwrap();

        let config = json!({
            "version": "2.0.0",
            "tasks": [{
                "label": "Search",
                "type": "shell",
                "command": "check",
                "problemMatcher": {
                    "owner": "search-owner",
                    "applyTo": "openDocuments",
                    "fileLocation": ["search", {
                        "include": ["${workspaceFolder}"],
                        "exclude": ["${workspaceFolder}/vendor"]
                    }],
                    "pattern": {
                        "regexp": "^([^:]+):(\\d+): (.*)$",
                        "file": 1,
                        "line": 2,
                        "message": 3
                    }
                }
            }]
        });
        let tasks = parse_tasks_json(&config.to_string()).unwrap();
        let def = &tasks[0].problem_matchers[0];
        assert_eq!(def.apply_to, "openDocuments");
        assert_eq!(def.file_location.kind, "search");
        assert_eq!(def.file_location.include.len(), 1);
        assert_eq!(def.file_location.exclude.len(), 1);

        let mut set = TaskProblemMatcherSet::new(
            &tasks[0].problem_matchers,
            None,
            Some(&root),
        );
        let problems = set.feed_bytes(
            b"deep/found.rs:3: first\nonly_vendor.rs:4: fallback\n",
        );
        assert_eq!(problems.len(), 2);
        assert_eq!(problems[0].path, root.join("src/deep/found.rs"));
        assert_eq!(problems[0].line, 2);
        assert_eq!(problems[0].apply_to, ProblemApplyTo::OpenDocuments);
        // Excluded directories are skipped, then resolution falls back to the
        // reported filename unchanged (VS Code absolute fallback).
        assert_eq!(problems[1].path, PathBuf::from("only_vendor.rs"));

        // Built-in defaults mirror VS Code's catalog (`gulp-tsc` is the only
        // built-in matcher limited to closed documents).
        let gulp = builtin_problem_matcher("gulp-tsc").unwrap();
        assert_eq!(gulp.apply_to, "closedDocuments");
        let ms = builtin_problem_matcher("msCompile").unwrap();
        assert_eq!(ms.apply_to, "allDocuments");

        // Base matcher inheritance keeps applyTo unless explicitly overridden.
        let inherited = ProblemMatcherContext {
            declares: BTreeMap::new(),
            global: Vec::new(),
        }
        .parse_matcher_object(
            &json!({
                "base": "$gulp-tsc",
                "owner": "custom",
                "fileLocation": "absolute",
                "pattern": {
                    "regexp": "^(.*):(\\d+): (.*)$",
                    "file": 1,
                    "line": 2,
                    "message": 3
                }
            }),
            None,
            0,
        )
        .unwrap();
        assert_eq!(inherited.apply_to, "closedDocuments");
        let overridden = ProblemMatcherContext {
            declares: BTreeMap::new(),
            global: Vec::new(),
        }
        .parse_matcher_object(
            &json!({
                "base": "$gulp-tsc",
                "applyTo": "allDocuments",
                "fileLocation": "absolute",
                "pattern": {
                    "regexp": "^(.*):(\\d+): (.*)$",
                    "file": 1,
                    "line": 2,
                    "message": 3
                }
            }),
            None,
            0,
        )
        .unwrap();
        assert_eq!(overridden.apply_to, "allDocuments");
        let _ = std::fs::remove_dir_all(&root);
    }

}
