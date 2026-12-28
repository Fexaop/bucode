//! Task problem matchers: contributed matcher definitions, line parsing,
//! background begins/ends state and diagnostic extraction.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use fancy_regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use super::settings::parse_jsonc;

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileLocationDef {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub base: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProblemPatternDef {
    #[serde(default)]
    pub regexp: String,
    #[serde(default)]
    pub file: Option<usize>,
    #[serde(default)]
    pub line: Option<usize>,
    #[serde(default)]
    pub column: Option<usize>,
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

#[derive(Default)]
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
    patterns: Vec<CompiledPattern>,
    background: Option<CompiledBackground>,
    active: bool,
    stage: usize,
    partial: PartialProblem,
    default_severity: u8,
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
    /// Labels of tasks that must run before this task.
    pub depends_on: Vec<String>,
    /// `parallel` (default in tasks.json) or `sequence`.
    pub depends_order: String,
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

fn parse_task_definition(value: &Value) -> Option<TaskDefinition> {
    let obj = value.as_object()?;
    if obj
        .get("hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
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
                .filter_map(|(key, value)| match value {
                    Value::String(text) => Some((key.clone(), text.clone())),
                    Value::Number(number) => Some((key.clone(), number.to_string())),
                    Value::Bool(flag) => Some((key.clone(), flag.to_string())),
                    _ => None,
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
    Some(TaskDefinition {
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
        depends_on,
        depends_order,
    })
}

/// Parse a JSONC `tasks.json` file into task definitions.
pub fn parse_tasks_json(text: &str) -> Result<Vec<TaskDefinition>, String> {
    let value = parse_jsonc(text).map_err(|e| format!("{e}"))?;
    let tasks = value
        .get("tasks")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(parse_task_definition)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(tasks)
}

/// Load tasks from `.vscode/tasks.json` then `.bucode/tasks.json`
/// (`.bucode` entries override by label).
pub fn load_task_definitions(root: &Path) -> Result<Vec<TaskDefinition>, String> {
    let candidates = [
        root.join(".vscode").join("tasks.json"),
        root.join(".bucode").join("tasks.json"),
    ];
    let mut tasks: Vec<TaskDefinition> = Vec::new();
    for path in candidates {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let parsed = parse_tasks_json(&text)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        for task in parsed {
            if let Some(existing) = tasks.iter_mut().find(|item| item.label == task.label) {
                *existing = task;
            } else {
                tasks.push(task);
            }
        }
    }
    Ok(tasks)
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

/// Resolve a task and its `dependsOn` chain into a tree that preserves
/// `dependsOrder: "sequence"` barriers and `"parallel"` fan-out. Compound tasks
/// without commands are omitted (only their dependency plan remains), repeated
/// dependencies run once, and cycles/unknown dependencies are rejected. Returns
/// `Ok(None)` when the requested root task is absent.
pub fn resolve_task_plan_tree(
    root: &Path,
    label: &str,
) -> Result<Option<TaskPlan>, String> {
    let tasks = load_task_definitions(root)?;
    if !tasks.iter().any(|task| task.label == label) {
        return Ok(None);
    }
    let mut visiting: Vec<String> = Vec::new();
    let mut done: BTreeSet<String> = BTreeSet::new();
    fn visit(
        label: &str,
        tasks: &[TaskDefinition],
        visiting: &mut Vec<String>,
        done: &mut BTreeSet<String>,
    ) -> Result<Option<TaskPlan>, String> {
        if done.contains(label) {
            return Ok(None);
        }
        if let Some(pos) = visiting.iter().position(|item| item == label) {
            let mut chain = visiting[pos..].to_vec();
            chain.push(label.to_string());
            return Err(format!("task dependency cycle: {}", chain.join(" -> ")));
        }
        let Some(task) = tasks.iter().find(|task| task.label == label) else {
            return Err(format!("task '{label}' not found"));
        };
        visiting.push(label.to_string());
        let mut children = Vec::new();
        for dep in &task.depends_on {
            if !tasks.iter().any(|candidate| candidate.label == *dep) {
                return Err(format!(
                    "task '{label}' depends on unknown task '{dep}'"
                ));
            }
            if let Some(child) = visit(dep, tasks, visiting, done)? {
                children.push(child);
            }
        }
        visiting.pop();
        done.insert(label.to_string());
        let dependencies = if children.is_empty() {
            None
        } else if task.depends_order == "sequence" {
            Some(TaskPlan::Sequence(children))
        } else {
            Some(TaskPlan::Parallel(children))
        };
        if task.is_compound() {
            return Ok(dependencies);
        }
        let own = TaskPlan::Task(task.clone());
        Ok(Some(match dependencies {
            Some(deps) => TaskPlan::Sequence(vec![deps, own]),
            None => own,
        }))
    }
    Ok(Some(visit(label, &tasks, &mut visiting, &mut done)?.unwrap_or(
        TaskPlan::Sequence(Vec::new()),
    )))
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
        let base = def
            .file_location
            .base
            .clone()
            .or_else(|| cwd.map(Path::to_path_buf))
            .or_else(|| workspace_root.map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."));
        let kind = if def.file_location.kind.is_empty() {
            "relative".to_string()
        } else {
            def.file_location.kind.to_ascii_lowercase()
        };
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
            patterns,
            background,
            active,
            stage: 0,
            partial: PartialProblem::default(),
            default_severity,
        })
    }

    fn resolve_path(&self, raw: &str) -> PathBuf {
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
        if let Some(line) = capture(pattern.line).and_then(|s| s.trim().parse::<usize>().ok()) {
            self.partial.line = Some(line.saturating_sub(1));
        }
        if let Some(column) =
            capture(pattern.column).and_then(|s| s.trim().parse::<usize>().ok())
        {
            self.partial.column = Some(column.saturating_sub(1));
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
                    found = self.finish_problem();
                    self.stage = 0;
                    self.partial = PartialProblem::default();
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
    pending: String,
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
            pending: String::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.matchers.is_empty()
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) -> Vec<TaskProblem> {
        if self.matchers.is_empty() {
            return Vec::new();
        }
        self.pending.push_str(&String::from_utf8_lossy(bytes));
        let mut out = Vec::new();
        while let Some(newline) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=newline).collect();
            let line = line.trim_end_matches(['\r', '\n']);
            for matcher in &mut self.matchers {
                if let Some(problem) = matcher.feed_line(line) {
                    out.push(problem);
                }
            }
        }
        if self.pending.len() > 1_048_576 {
            let drain = self.pending.len() - 65_536;
            self.pending.drain(..drain);
        }
        out
    }

    pub fn finish(&mut self) -> Vec<TaskProblem> {
        if self.matchers.is_empty() || self.pending.is_empty() {
            return Vec::new();
        }
        let line = std::mem::take(&mut self.pending);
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
}
