//! `Tasks: Run Task` picker and local `.vscode/tasks.json` dependency runner.
//!
//! Task definitions are loaded once when the picker opens so palette filtering
//! never touches disk per keystroke. Running a task expands its `dependsOn`
//! chain through [`resolve_task_plan_tree`] and drives the resulting
//! sequence/parallel plan with the same lifecycle hooks as pre-launch tasks.

use std::path::{Path, PathBuf};

use blenderui::prelude::*;

use crate::model::launch::substitute_launch_vars;
use crate::model::task::{
    TaskDefinition, TaskPlan, load_task_definitions, resolve_task_plan_tree,
};
use crate::services::exthost::ExtTaskExecution;

use super::{PaletteMode, Workbench};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LocalTaskNodeState {
    Pending,
    Running(String),
    Done,
}

#[derive(Clone, Debug)]
pub(super) enum LocalTaskPlanState {
    Task {
        task: TaskDefinition,
        state: LocalTaskNodeState,
    },
    Sequence {
        children: Vec<LocalTaskPlanState>,
        next: usize,
    },
    Parallel {
        children: Vec<LocalTaskPlanState>,
    },
}

impl LocalTaskPlanState {
    fn from_plan(plan: TaskPlan) -> Self {
        match plan {
            TaskPlan::Task(task) => LocalTaskPlanState::Task {
                task,
                state: LocalTaskNodeState::Pending,
            },
            TaskPlan::Sequence(children) => LocalTaskPlanState::Sequence {
                children: children.into_iter().map(Self::from_plan).collect(),
                next: 0,
            },
            TaskPlan::Parallel(children) => LocalTaskPlanState::Parallel {
                children: children.into_iter().map(Self::from_plan).collect(),
            },
        }
    }

    fn is_done(&self) -> bool {
        match self {
            LocalTaskPlanState::Task { state, .. } => *state == LocalTaskNodeState::Done,
            LocalTaskPlanState::Sequence { children, next } => *next >= children.len(),
            LocalTaskPlanState::Parallel { children } => {
                children.iter().all(Self::is_done)
            }
        }
    }

    fn advance(
        &mut self,
        next_id: &mut u64,
        ready: &mut Vec<(String, TaskDefinition)>,
    ) {
        match self {
            LocalTaskPlanState::Task { task, state } => {
                if *state == LocalTaskNodeState::Pending {
                    *next_id += 1;
                    let execution_id = format!("local-task-{}", *next_id);
                    *state = LocalTaskNodeState::Running(execution_id.clone());
                    ready.push((execution_id, task.clone()));
                }
            }
            LocalTaskPlanState::Sequence { children, next } => {
                while *next < children.len() {
                    children[*next].advance(next_id, ready);
                    if children[*next].is_done() {
                        *next += 1;
                    } else {
                        break;
                    }
                }
            }
            LocalTaskPlanState::Parallel { children } => {
                for child in children {
                    child.advance(next_id, ready);
                }
            }
        }
    }

    fn mark_exit(&mut self, execution_id: &str) -> Option<String> {
        match self {
            LocalTaskPlanState::Task { task, state } => {
                if matches!(state, LocalTaskNodeState::Running(id) if id == execution_id) {
                    *state = LocalTaskNodeState::Done;
                    Some(task.label.clone())
                } else {
                    None
                }
            }
            LocalTaskPlanState::Sequence { children, .. }
            | LocalTaskPlanState::Parallel { children } => {
                for child in children {
                    if let Some(label) = child.mark_exit(execution_id) {
                        return Some(label);
                    }
                }
                None
            }
        }
    }

    fn collect_running_ids(&self, out: &mut Vec<String>) {
        match self {
            LocalTaskPlanState::Task { state, .. } => {
                if let LocalTaskNodeState::Running(id) = state {
                    out.push(id.clone());
                }
            }
            LocalTaskPlanState::Sequence { children, .. }
            | LocalTaskPlanState::Parallel { children } => {
                for child in children {
                    child.collect_running_ids(out);
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct LocalTaskRun {
    pub name: String,
    pub plan: LocalTaskPlanState,
}

/// Resolve a local task definition into the execution payload consumed by
/// `start_extension_task`, substituting workspace/file variables. Mirrors the
/// debug prelaunch resolver until task-level `inputs` are shared.
fn resolve_local_task_execution(
    task: TaskDefinition,
    root: &Path,
    active_file: Option<&Path>,
) -> ExtTaskExecution {
    let sub = |text: &str| substitute_launch_vars(text, Some(root), active_file);
    let command = task.command.as_deref().map(sub);
    let process = if task.kind == "process" {
        command.clone()
    } else {
        None
    };
    let shell_command_line =
        if task.kind == "shell" && task.args.is_empty() && task.command_line.is_none() {
            command.clone()
        } else {
            task.command_line.as_deref().map(sub)
        };
    let command = if process.is_some() || shell_command_line.is_some() {
        None
    } else {
        command
    };
    let cwd = task.cwd.as_ref().map(|path| {
        let text = sub(&path.to_string_lossy());
        let path = PathBuf::from(text);
        if path.is_absolute() {
            path
        } else {
            root.join(path)
        }
    });
    let problem_matchers = task
        .problem_matchers
        .iter()
        .filter(|def| !def.name.is_empty())
        .map(|def| def.name.clone())
        .collect();
    ExtTaskExecution {
        name: task.label,
        source: "tasks.json".to_string(),
        kind: task.kind,
        command_line: shell_command_line,
        command,
        args: task.args.iter().map(|arg| sub(arg)).collect(),
        process,
        cwd,
        env: task
            .env
            .into_iter()
            .map(|(key, value)| (key, sub(&value)))
            .collect(),
        shell_path: task.shell_path.as_deref().map(sub),
        shell_args: task.shell_args.iter().map(|arg| sub(arg)).collect(),
        is_background: task.is_background,
        problem_matchers,
        problem_matcher_defs: task.problem_matchers,
    }
}

impl Workbench {
    pub(crate) fn run_task_command(
        &mut self,
        label: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        match label.map(str::trim).filter(|label| !label.is_empty()) {
            Some(label) => {
                let label = label.to_string();
                self.run_local_task(&label, cx);
            }
            None => self.open_task_picker(cx),
        }
    }

    pub(crate) fn open_task_picker(&mut self, cx: &mut Context<Self>) {
        self.task_picker_tasks.clear();
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some("Tasks require an open folder".to_string());
            cx.notify();
            return;
        };
        match load_task_definitions(&root) {
            Ok(tasks) => {
                self.task_picker_tasks = tasks.into_iter().filter(|task| !task.hidden).collect();
            }
            Err(error) => {
                self.status_message = Some(format!("Tasks: {error}"));
                cx.notify();
                return;
            }
        }
        if self.task_picker_tasks.is_empty() {
            self.status_message = Some("No tasks found in tasks.json".to_string());
            cx.notify();
            return;
        }
        self.open_palette(PaletteMode::Tasks);
        cx.notify();
    }

    pub(super) fn run_local_task(&mut self, label: &str, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.root.clone() else {
            self.status_message = Some(format!("Task '{label}' requires an open folder"));
            cx.notify();
            return;
        };
        match resolve_task_plan_tree(&root, label) {
            Ok(Some(plan)) => {
                let state = LocalTaskPlanState::from_plan(plan);
                if state.is_done() {
                    self.status_message = Some(format!("Task '{label}' completed"));
                    cx.notify();
                    return;
                }
                self.local_task_run = Some(LocalTaskRun {
                    name: label.to_string(),
                    plan: state,
                });
                self.local_task_drive(cx);
            }
            Ok(None) => {
                self.status_message = Some(format!("Task '{label}' not found"));
                cx.notify();
            }
            Err(error) => {
                self.status_message = Some(format!("Task '{label}': {error}"));
                cx.notify();
            }
        }
    }

    pub(super) fn local_task_drive(&mut self, cx: &mut Context<Self>) {
        let Some(mut run) = self.local_task_run.take() else {
            return;
        };
        let root = self.workspace.root.clone();
        let active_file = self.active_doc().and_then(|open| open.doc.path.clone());
        let mut failure: Option<String> = None;
        let mut running_labels: Vec<String> = Vec::new();
        'drive: loop {
            let mut ready = Vec::new();
            run.plan.advance(&mut self.task_execution_counter, &mut ready);
            if ready.is_empty() {
                break;
            }
            for (execution_id, task) in ready {
                let label = task.label.clone();
                let Some(root) = root.as_deref() else {
                    failure = Some(format!("Task '{label}' requires a workspace folder"));
                    break 'drive;
                };
                let execution =
                    resolve_local_task_execution(task, root, active_file.as_deref());
                let background = execution.is_background;
                match self.start_extension_task(execution_id.clone(), execution, cx) {
                    Ok(()) => {
                        if background {
                            run.plan.mark_exit(&execution_id);
                        } else if !running_labels.contains(&label) {
                            running_labels.push(label);
                        }
                    }
                    Err(error) => {
                        failure = Some(format!("Task '{label}' failed to start: {error}"));
                        break 'drive;
                    }
                }
            }
        }
        if let Some(message) = failure {
            let mut running_ids = Vec::new();
            run.plan.collect_running_ids(&mut running_ids);
            drop(run);
            for execution_id in running_ids {
                self.terminate_local_task(&execution_id, cx);
            }
            self.status_message = Some(message);
            cx.notify();
            return;
        }
        if run.plan.is_done() {
            self.status_message = Some(format!("Task '{}' completed", run.name));
            cx.notify();
            return;
        }
        if let Some(label) = running_labels.first() {
            self.status_message = Some(format!("Running task '{label}'"));
        } else {
            self.status_message = Some(format!("Running task '{}'", run.name));
        }
        self.local_task_run = Some(run);
        cx.notify();
    }

    pub(crate) fn local_task_exited(
        &mut self,
        execution_id: &str,
        exit_code: Option<i32>,
        cx: &mut Context<Self>,
    ) {
        let Some(mut run) = self.local_task_run.take() else {
            return;
        };
        let Some(label) = run.plan.mark_exit(execution_id) else {
            self.local_task_run = Some(run);
            return;
        };
        if exit_code != Some(0) {
            let code = exit_code.unwrap_or(-1);
            let mut running_ids = Vec::new();
            run.plan.collect_running_ids(&mut running_ids);
            drop(run);
            for id in running_ids {
                self.terminate_local_task(&id, cx);
            }
            self.status_message = Some(format!("Task '{label}' exited with code {code}"));
            cx.notify();
            return;
        }
        self.local_task_run = Some(run);
        self.local_task_drive(cx);
    }

    fn terminate_local_task(&mut self, execution_id: &str, cx: &mut Context<Self>) {
        if self.task_execution_id.as_deref() == Some(execution_id)
            || self
                .task_terminals
                .iter()
                .any(|terminal| terminal.execution_id == execution_id)
        {
            self.on_task_terminate(execution_id, cx);
        }
    }
}
